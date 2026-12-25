//! Read-only T3 Code host exchange view (`tapes-exchange/1`).
//!
//! T3 Code's `statev2.sqlite` holds a mutable host projection of thread
//! messages and turn items. This view reads that projection strictly read-only
//! via single-thread indexed queries and keeps it separate from native
//! transcripts: it never annotates or mutates native `Turn.origin`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::T3Thread;
use crate::t3::{harness_of, native_session_id, sql_literal, T3Store};

pub const EXCHANGE_SCHEMA: &str = "tapes-exchange/1";
pub const EXCHANGE_BASIS: &str = "t3-projection";
pub const DEFAULT_EXCHANGE_PROMPTS: usize = 3;
pub const MAX_EXCHANGE_PROMPTS: usize = 200;
pub const OPERATOR_INDEX_ROWS: usize = 8;
pub const OPERATOR_INDEX_SNIPPET_CHARS: usize = 80;
pub const DEFAULT_TURN_CHARS: usize = 4_000;
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024;
pub const MIN_MAX_BYTES: usize = 1024;
pub const MAX_MAX_BYTES: usize = 8 * 1024 * 1024;

const MAX_EXCHANGE_SQLITE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROVIDER_THREADS: usize = 64;
const MAX_DELEGATE_ROWS: usize = 4096;
/// Lower bound on the serialized JSON size of one `ExchangeDelegate` (including comma).
/// Used to bound the SQL `LIMIT` safely without changing byte-budget results.
const MIN_DELEGATE_JSON_BYTES: usize = 80;
const SNIPPET_SQL_FETCH_CHARS: usize = 320;
/// Cap on `delegatedCompletion` and `notification` payloads fetched from SQLite.
const MAX_METADATA_JSON_CHARS: usize = 4_096;

const THREADS: &str = "orchestration_v2_projection_threads";
const PROVIDER_THREADS: &str = "orchestration_v2_projection_provider_threads";
const MESSAGES: &str = "orchestration_v2_projection_messages";
const TURN_ITEMS: &str = "orchestration_v2_projection_turn_items";
const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
const HANDOFFS: &str = "orchestration_v2_projection_context_handoffs";
const RUNS: &str = "orchestration_v2_projection_runs";

const REQUIRED_SCHEMA: &[(&str, &[&str])] = &[
    (
        THREADS,
        &[
            "thread_id",
            "title",
            "default_provider",
            "active_provider_thread_id",
            "deleted_at",
            "payload_json",
        ],
    ),
    (
        PROVIDER_THREADS,
        &[
            "provider_thread_id",
            "thread_id",
            "last_run_ordinal",
            "payload_json",
        ],
    ),
    (
        MESSAGES,
        &[
            "message_id",
            "thread_id",
            "role",
            "created_at",
            "payload_json",
        ],
    ),
    (
        TURN_ITEMS,
        &[
            "turn_item_id",
            "thread_id",
            "provider_thread_id",
            "provider_turn_id",
            "ordinal",
            "type",
            "payload_json",
        ],
    ),
];

const REQUIRED_SUBAGENTS_SCHEMA: &[(&str, &[&str])] = &[(
    SUBAGENTS,
    &[
        "subagent_id",
        "thread_id",
        "run_id",
        "provider_thread_id",
        "child_thread_id",
        "origin",
        "status",
        "started_at",
        "completed_at",
        "updated_at",
        "driver",
        "provider_instance_id",
        "completion_delivery_state",
    ],
)];

const REQUIRED_CHILD_RESOLUTION_SCHEMA: &[(&str, &[&str])] = &[
    (
        THREADS,
        &[
            "thread_id",
            "title",
            "active_provider_thread_id",
            "deleted_at",
        ],
    ),
    (
        PROVIDER_THREADS,
        &[
            "provider_thread_id",
            "thread_id",
            "last_run_ordinal",
            "payload_json",
        ],
    ),
];

const OPTIONAL_RUNS_COLS: &[&str] = &["run_id", "thread_id", "provider_thread_id"];

/// Options controlling one `tapes exchange` read.
#[derive(Clone, Debug)]
pub struct ExchangeOptions {
    pub prompts: usize,
    pub from: Option<String>,
    pub to: Option<String>,
    pub turn_chars: usize,
    pub max_bytes: usize,
    pub delegates: bool,
    pub delegate_status: Option<String>,
    /// Optional row cap applied after running-first delegate ordering.
    /// Defaults to `None` so library callers retain all delegates up to the
    /// hard safety bound.
    pub max_delegates: Option<usize>,
}

impl Default for ExchangeOptions {
    fn default() -> Self {
        Self {
            prompts: DEFAULT_EXCHANGE_PROMPTS,
            from: None,
            to: None,
            turn_chars: DEFAULT_TURN_CHARS,
            max_bytes: DEFAULT_MAX_BYTES,
            delegates: false,
            delegate_status: None,
            max_delegates: None,
        }
    }
}

impl ExchangeOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.prompts <= MAX_EXCHANGE_PROMPTS,
            "--prompts must be at most {MAX_EXCHANGE_PROMPTS}"
        );
        ensure!(
            (MIN_MAX_BYTES..=MAX_MAX_BYTES).contains(&self.max_bytes),
            "--max-bytes must be between {MIN_MAX_BYTES} and {MAX_MAX_BYTES} bytes"
        );
        if let Some(status) = &self.delegate_status {
            let trimmed = status.trim();
            ensure!(!trimmed.is_empty(), "--delegate-status cannot be empty");
            ensure!(
                !trimmed.chars().any(char::is_control),
                "--delegate-status cannot contain control characters"
            );
        }
        Ok(())
    }
}

/// Top-level `tapes-exchange/1` host view response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeView {
    pub schema: String,
    pub basis: String,
    pub read_at: DateTime<Utc>,
    pub database: PathBuf,
    pub caveat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_command: Option<String>,
    pub thread: ExchangeThread,
    pub counts: ExchangeCounts,
    pub window: ExchangeWindow,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "ExchangeTruncation::is_empty")]
    pub truncation: ExchangeTruncation,
    pub operator_index: Vec<OperatorIndexEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_handoff: Option<ProviderHandoff>,
    pub exchanges: Vec<ExchangePair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegates_summary: Option<DelegateSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegates: Option<Vec<ExchangeDelegate>>,
}

/// A prepared context selection for the active provider thread. The host
/// record alone cannot establish delivery or that any instruction was read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHandoff {
    pub item_id: String,
    pub strategy: String,
    pub target_run: u64,
    pub first_run: u64,
    pub last_run: u64,
    pub selected_items: u64,
    pub omitted_items: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<String>,
    pub prompt_coverage: BTreeMap<String, String>,
}

/// Advisory rollup of T3 host-projected delegates for one T3 thread
/// (`basis: "t3-projection"`, mutable host state rather than native stop evidence).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegateSummary {
    pub total: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_status: BTreeMap<String, usize>,
    pub app_owned: usize,
    pub provider_native: usize,
    pub other_origin: usize,
    pub drill_down_command: String,
}

/// One T3 host-projected subagent / delegated child row (`basis: "t3-projection"`).
///
/// Mutable host orchestration state from `orchestration_v2_projection_subagents`,
/// kept strictly separate from native stop-evidence (`tapes-lineage/5`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeDelegate {
    pub subagent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread_id: Option<String>,
    pub origin: String,
    pub native_lineage: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_delivery_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_provider_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_provider_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_deleted: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_native_sessions: Vec<ExchangeNativeSession>,
}

/// Read-only host-projected delegates and advisory summary for one T3 thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDelegates {
    pub basis: String,
    pub summary: DelegateSummary,
    pub delegates: Vec<ExchangeDelegate>,
}

/// Metadata for the T3 thread and the native sessions it has run on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeThread {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    pub link: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_thread_id: Option<String>,
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_sessions: Vec<ExchangeNativeSession>,
}

/// One provider session associated with the thread in T3's projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeNativeSession {
    pub provider_thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_ordinal: Option<i64>,
    pub active: bool,
}

/// Thread-wide message counts by role and narrow Ballot 3a classification.
///
/// For `role = 'user'`, the five classification buckets are mutually exclusive
/// and partition all user-role rows:
/// `operator + user_server + agent + unrecorded + other == user_role_messages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeCounts {
    pub total_messages: usize,
    pub non_user_messages: usize,
    pub user_role_messages: usize,
    pub operator: usize,
    pub user_server: usize,
    pub agent: usize,
    pub unrecorded: usize,
    pub other: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub invalid_json: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub user_role_by_origin: BTreeMap<String, usize>,
}

/// Window bounds and budgets applied to the selected operator exchanges.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeWindow {
    pub prompts_requested: usize,
    pub prompts_returned: usize,
    pub operator_prompts_in_range: usize,
    pub omitted_before: usize,
    pub omitted_after: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_status: Option<String>,
    pub turn_chars: usize,
    pub max_bytes: usize,
}

/// Explicit truncation reasons for the exchange view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeTruncation {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub window_omitted: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn_chars_truncated: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_by_byte_budget: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delegates_omitted_by_byte_budget: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delegates_omitted_by_limit: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff_omitted_by_byte_budget: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_bytes_capped: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_bytes_exceeded: bool,
}

impl ExchangeTruncation {
    pub fn is_empty(&self) -> bool {
        self.window_omitted == 0
            && self.turn_chars_truncated == 0
            && self.omitted_by_byte_budget == 0
            && self.delegates_omitted_by_byte_budget == 0
            && self.delegates_omitted_by_limit == 0
            && !self.handoff_omitted_by_byte_budget
            && !self.max_bytes_capped
            && !self.max_bytes_exceeded
    }
}

/// One row of the compact 8-row operator-prompt index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorIndexEntry {
    pub message_id: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_intent: Option<String>,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_truncated: Option<bool>,
}

/// One classified operator prompt paired with the closing assistant message
/// before the next user-role row (if any).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangePair {
    pub prompt: ExchangeMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<ExchangeMessage>,
    /// Other inputs until the next operator prompt.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub intervening_by_origin: BTreeMap<String, usize>,
    /// Last assistant activity after an intervening input. May concern a different task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub later_assistant: Option<ExchangeMessage>,
}

/// Native item pointer recorded on a T3 projection turn item, when present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeItemRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strength: Option<String>,
}

/// One projected message with raw T3 host metadata and bounded text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeMessage {
    pub message_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classification: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_completion: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_item_ref: Option<NativeItemRef>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_chars: Option<usize>,
}

#[derive(Clone, Debug)]
enum BoundAnchor {
    Message {
        norm_ts: String,
        created_at: String,
        message_id: String,
    },
    Timestamp {
        norm_ts: String,
    },
}

#[derive(Clone, Debug, Default)]
struct TurnItemMeta {
    ordinal: i64,
    provider_thread_id: Option<String>,
    provider_turn_id: Option<String>,
    input_intent: Option<String>,
    native_item_ref: Option<NativeItemRef>,
}

/// Read the bounded T3 host exchange view for `thread_id`.
pub fn read(store: &T3Store, thread_id: &str, options: &ExchangeOptions) -> Result<ExchangeView> {
    options.validate()?;
    let database = store.database();
    ensure!(
        store.exists(),
        "there is no T3 store at {}; T3CODE_HOME names its base directory",
        database.display()
    );

    let delegate_status = options
        .delegate_status
        .as_deref()
        .map(str::trim)
        .map(str::to_owned);
    let include_delegates = options.delegates || delegate_status.is_some();

    let (has_runs_join, has_handoffs) = probe_schema(store, include_delegates)?;

    let from_anchor = options
        .from
        .as_deref()
        .map(|raw| resolve_bound(store, thread_id, "--from", raw))
        .transpose()?;
    let to_anchor = options
        .to
        .as_deref()
        .map(|raw| resolve_bound(store, thread_id, "--to", raw))
        .transpose()?;
    if let (Some(from), Some(to)) = (&from_anchor, &to_anchor) {
        if bound_after(from, to) {
            bail!(
                "--from `{}` is after --to `{}`",
                options.from.as_deref().unwrap_or_default(),
                options.to.as_deref().unwrap_or_default()
            );
        }
    }

    let tid_sql = sql_literal(thread_id)?;
    let main_sql = build_exchange_query(
        &tid_sql,
        options.prompts,
        options.turn_chars,
        from_anchor.as_ref(),
        to_anchor.as_ref(),
    )?;
    let rows = store.query(&main_sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    let row = rows
        .first()
        .ok_or_else(|| anyhow!("the T3 store returned no row for thread {thread_id}"))?;

    let thread_val = embedded(row, "thread")?;
    let counts_val = embedded(row, "counts")?
        .ok_or_else(|| anyhow!("the T3 store returned no counts for thread {thread_id}"))?;
    let total_messages = counts_val["total_messages"].as_u64().unwrap_or(0) as usize;

    if thread_val.is_none() && total_messages == 0 {
        bail!(
            "T3 thread {thread_id} is not in the T3 store {}",
            database.display()
        );
    }

    let mut counts = parse_counts(&counts_val, embedded(row, "user_role_by_origin")?);
    let operator_in_range = counts_val["operator_in_range"].as_u64().unwrap_or(0) as usize;
    let providers_val = embedded(row, "providers")?;
    let index_val = embedded(row, "prompt_index")?;
    let pairs_val = embedded(row, "pairs")?;
    let env_id = store.environment_id();

    let (thread, native_command) = parse_thread(
        thread_id,
        env_id.clone(),
        thread_val.as_ref(),
        providers_val.as_ref(),
    );

    let mut index_rows = parse_index_rows(index_val.as_ref());
    let mut exchange_pairs = parse_exchange_pairs(pairs_val.as_ref(), options.turn_chars);

    let mut needed_ids = BTreeSet::new();
    for entry in &index_rows {
        needed_ids.insert(entry.message_id.clone());
    }
    for pair in &exchange_pairs {
        needed_ids.insert(pair.prompt.message_id.clone());
        for assistant in pair.assistant.iter().chain(&pair.later_assistant) {
            needed_ids.insert(assistant.message_id.clone());
        }
    }

    if !needed_ids.is_empty() {
        let turn_items = fetch_turn_items(store, &tid_sql, &needed_ids)?;
        for entry in &mut index_rows {
            if let Some(meta) = turn_items.get(&entry.message_id) {
                entry.input_intent.clone_from(&meta.input_intent);
            }
        }
        for pair in &mut exchange_pairs {
            if let Some(meta) = turn_items.get(&pair.prompt.message_id) {
                apply_turn_item_meta(&mut pair.prompt, meta, true);
            }
            for assistant in pair.assistant.iter_mut().chain(&mut pair.later_assistant) {
                if let Some(meta) = turn_items.get(&assistant.message_id) {
                    apply_turn_item_meta(assistant, meta, false);
                }
            }
        }
    }

    // Recompute user_role_by_origin completeness sanity (no mutation needed, just ensure counts ready).
    let _ = &mut counts;

    let (delegates_summary, delegates, delegates_omitted_by_budget, delegates_omitted_by_limit) =
        if include_delegates {
            let effective_limit = options
                .max_delegates
                .map_or(MAX_DELEGATE_ROWS, |limit| limit.min(MAX_DELEGATE_ROWS));
            let budget_limit =
                (options.max_bytes / MIN_DELEGATE_JSON_BYTES).clamp(1, MAX_DELEGATE_ROWS);
            let row_limit = effective_limit.min(budget_limit);
            let fetched = fetch_thread_delegates(
                store,
                thread_id,
                &tid_sql,
                env_id,
                has_runs_join,
                row_limit,
                delegate_status.as_deref(),
            )?;
            let matching_total = match delegate_status.as_deref() {
                Some(status) => fetched.summary.by_status.get(status).copied().unwrap_or(0),
                None => fetched.summary.total,
            };
            let omitted_by_limit = matching_total.saturating_sub(effective_limit);
            let omitted_by_budget = matching_total
                .min(effective_limit)
                .saturating_sub(fetched.delegates.len());
            (
                Some(fetched.summary),
                Some(fetched.delegates),
                omitted_by_budget,
                omitted_by_limit,
            )
        } else {
            (None, None, 0, 0)
        };

    let prompts_returned = exchange_pairs.len();
    let (omitted_before, omitted_after) = if options.from.is_some() {
        (0, operator_in_range.saturating_sub(prompts_returned))
    } else {
        (operator_in_range.saturating_sub(prompts_returned), 0)
    };

    let caveat = match &native_command {
        Some(cmd) => format!(
            "T3 projection text is a mutable host read model, not an authoritative provider transcript. For authoritative provider bytes, read the native recording with: {cmd}"
        ),
        None => "T3 projection text is a mutable host read model, not an authoritative provider transcript. For authoritative provider bytes, use `tapes show <native> --turns` once a supported native recording exists.".to_owned(),
    };

    // An optional projection can disappear or change shape independently
    // of the message store. Its failure cannot prevent ordinary recovery.
    let provider_handoff = thread
        .active_provider_thread_id
        .as_deref()
        .filter(|_| has_handoffs)
        .and_then(|active| {
            read_handoff(store, &tid_sql, active, &index_rows)
                .ok()
                .flatten()
        });
    let mut view = ExchangeView {
        provider_handoff,
        schema: EXCHANGE_SCHEMA.to_owned(),
        basis: EXCHANGE_BASIS.to_owned(),
        read_at: Utc::now(),
        database,
        caveat,
        native_command,
        thread,
        counts,
        window: ExchangeWindow {
            prompts_requested: options.prompts,
            prompts_returned,
            operator_prompts_in_range: operator_in_range,
            omitted_before,
            omitted_after,
            from: options.from.clone(),
            to: options.to.clone(),
            delegate_status,
            turn_chars: options.turn_chars,
            max_bytes: options.max_bytes,
        },
        truncated: false,
        truncation: ExchangeTruncation {
            delegates_omitted_by_byte_budget: delegates_omitted_by_budget,
            delegates_omitted_by_limit,
            handoff_omitted_by_byte_budget: false,
            max_bytes_capped: delegates_omitted_by_budget > 0,
            ..ExchangeTruncation::default()
        },
        operator_index: index_rows,
        exchanges: exchange_pairs,
        delegates_summary,
        delegates,
    };

    enforce_byte_budget(&mut view, options.max_bytes, options.from.is_some())?;
    finalize_truncation(&mut view);
    Ok(view)
}

/// Read a lightweight advisory summary of host-projected delegates for one T3
/// thread (`basis: "t3-projection"`), without reading messages or full delegate
/// rows. Intended for downstream advisory surfaces that need status counts plus
/// one fixed `tapes exchange --delegates <link>` drill-down command.
pub fn summarize_thread_delegates(store: &T3Store, thread_id: &str) -> Result<DelegateSummary> {
    let database = store.database();
    ensure!(
        store.exists(),
        "there is no T3 store at {}; T3CODE_HOME names its base directory",
        database.display()
    );
    probe_tables(store, REQUIRED_SUBAGENTS_SCHEMA, &[])?;

    let tid_sql = sql_literal(thread_id)?;
    let sql = format!(
        "SELECT status, origin, COUNT(*) AS count \
         FROM {SUBAGENTS} \
         WHERE thread_id = {tid_sql} \
         GROUP BY status, origin \
         ORDER BY status, origin"
    );
    let rows = store.query(&sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    Ok(build_delegate_summary(
        thread_id,
        store.environment_id(),
        &rows,
    ))
}

/// Read all host-projected delegates across all provider spans of one T3 thread
/// along with their advisory `DelegateSummary` (`basis: "t3-projection"`).
pub fn read_thread_delegates(store: &T3Store, thread_id: &str) -> Result<ThreadDelegates> {
    let database = store.database();
    ensure!(
        store.exists(),
        "there is no T3 store at {}; T3CODE_HOME names its base directory",
        database.display()
    );
    let mut required = Vec::with_capacity(
        REQUIRED_SUBAGENTS_SCHEMA.len() + REQUIRED_CHILD_RESOLUTION_SCHEMA.len(),
    );
    required.extend_from_slice(REQUIRED_SUBAGENTS_SCHEMA);
    required.extend_from_slice(REQUIRED_CHILD_RESOLUTION_SCHEMA);
    let present = probe_tables(store, &required, &[RUNS])?;
    let has_runs_join = has_columns(&present, RUNS, OPTIONAL_RUNS_COLS);

    let tid_sql = sql_literal(thread_id)?;
    fetch_thread_delegates(
        store,
        thread_id,
        &tid_sql,
        store.environment_id(),
        has_runs_join,
        MAX_DELEGATE_ROWS,
        None,
    )
}

fn probe_schema(store: &T3Store, include_delegates: bool) -> Result<(bool, bool)> {
    let mut required = REQUIRED_SCHEMA.to_vec();
    if include_delegates {
        required.extend_from_slice(REQUIRED_SUBAGENTS_SCHEMA);
    }
    let present = probe_tables(store, &required, &[RUNS, HANDOFFS])?;
    let has_handoffs = has_columns(
        &present,
        HANDOFFS,
        &[
            "context_handoff_id",
            "thread_id",
            "target_run_id",
            "to_provider_thread_id",
            "strategy",
            "status",
            "payload_json",
        ],
    ) && has_columns(
        &present,
        RUNS,
        &["run_id", "thread_id", "ordinal", "provider_thread_id"],
    ) && has_columns(&present, TURN_ITEMS, &["run_id"]);
    Ok((
        has_columns(&present, RUNS, OPTIONAL_RUNS_COLS),
        has_handoffs,
    ))
}

/// Join the latest target run to its marker, never a nearby turn or a
/// similarly named model. Only aggregate counts and exact prompt identities
/// cross the SQLite boundary. The history and summary stay in the host.
fn read_handoff(
    store: &T3Store,
    tid: &str,
    active: &str,
    index: &[OperatorIndexEntry],
) -> Result<Option<ProviderHandoff>> {
    let provider = sql_literal(active)?;
    let prompts = index
        .iter()
        .map(|p| sql_literal(&p.message_id))
        .collect::<Result<Vec<_>>>()?
        .join(",");
    let sql = format!(
        r#"
        WITH newest AS MATERIALIZED (
          SELECT h.context_handoff_id, r.ordinal AS target_run
          FROM {HANDOFFS} h JOIN {RUNS} r ON r.run_id=h.target_run_id
            AND r.thread_id=h.thread_id AND r.provider_thread_id=h.to_provider_thread_id
          WHERE h.thread_id={tid} AND h.to_provider_thread_id={provider}
          ORDER BY r.ordinal DESC LIMIT 2
        ), latest AS MATERIALIZED (
          SELECT h.*, n.target_run FROM newest n
          JOIN {HANDOFFS} h ON h.context_handoff_id=n.context_handoff_id
          WHERE h.thread_id={tid} AND h.to_provider_thread_id={provider}
            AND n.target_run=(SELECT max(target_run) FROM newest)
            AND (SELECT count(*) FROM newest WHERE target_run=n.target_run)=1
            AND length(CAST(h.payload_json AS BLOB)) <= {MAX_EXCHANGE_SQLITE_BYTES}
            AND json_valid(h.payload_json)
        ), coverage AS MATERIALIZED (
          SELECT json_extract(m.value,'$.itemId') AS item_id, 'selected' AS disposition
          FROM latest h, json_each(h.payload_json,'$.history.messages') m
          WHERE json_type(h.payload_json,'$.history.messages')='array' AND m.type='object'
          UNION ALL
          SELECT o.value, 'omitted'
          FROM latest h, json_each(h.payload_json,'$.history.omittedItemIds') o
          WHERE json_type(h.payload_json,'$.history.omittedItemIds')='array' AND o.type='text'
        ), prompts AS MATERIALIZED (
          SELECT turn_item_id, json_extract(payload_json,'$.messageId') AS message_id
          FROM {TURN_ITEMS}
          WHERE thread_id={tid} AND type IN ('user_message','assistant_message')
            AND json_valid(payload_json) AND json_extract(payload_json,'$.messageId') IN ({prompts})
            AND type='user_message'
        )
        SELECT i.turn_item_id AS item_id, h.strategy, h.target_run,
          json_extract(h.payload_json,'$.coveredRunOrdinals.from') AS first_run,
          json_extract(h.payload_json,'$.coveredRunOrdinals.to') AS last_run,
          json_array_length(h.payload_json,'$.history.messages') AS selected_items,
          json_extract(h.payload_json,'$.history.omittedItems') AS omitted_items,
          CASE WHEN json_valid(i.payload_json)
            AND json_type(i.payload_json,'$.fromModelSelections')='array'
            AND json_array_length(i.payload_json,'$.fromModelSelections')=1
            THEN json_extract(i.payload_json,'$.fromModelSelections[0].model') END AS from_model,
          CASE WHEN json_valid(i.payload_json)
            THEN json_extract(i.payload_json,'$.toModel') END AS to_model,
          (SELECT json_group_object(message_id, disposition) FROM (
            SELECT p.message_id, min(c.disposition) AS disposition
            FROM prompts p LEFT JOIN coverage c ON c.item_id=p.turn_item_id
            GROUP BY p.message_id HAVING COUNT(*)=1 AND COUNT(c.disposition)=1
          )) AS prompt_coverage
        FROM latest h JOIN {TURN_ITEMS} i
          ON i.thread_id=h.thread_id AND i.run_id=h.target_run_id
          AND i.provider_thread_id=h.to_provider_thread_id AND i.type='handoff'
          AND json_valid(i.payload_json)
          AND CASE WHEN json_valid(i.payload_json)
            THEN json_extract(i.payload_json,'$.contextHandoffId') END = h.context_handoff_id
        WHERE h.status='ready' AND h.strategy IN ('full_thread_summary','delta_since_target_last_seen')
          AND json_type(h.payload_json,'$.history.messages')='array'
          AND json_type(h.payload_json,'$.history.omittedItems')='integer'
        LIMIT 2"#
    );
    let rows = store.query(&sql, 16384)?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let mut value = row.clone();
    value["prompt_coverage"] = embedded(row, "prompt_coverage")?.unwrap_or_default();
    let info: ProviderHandoff = serde_json::from_value(value)?;
    if info.first_run == 0
        || info.first_run > info.last_run
        || info.last_run >= info.target_run
        || info.item_id.is_empty()
        || info.item_id.len() > 1024
        || info.item_id.contains(char::is_control)
        || info
            .from_model
            .iter()
            .chain(&info.to_model)
            .any(|name| name.is_empty() || name.len() > 128 || name.contains(char::is_control))
    {
        return Ok(None);
    }
    Ok(Some(info))
}

fn has_columns(present: &HashMap<String, BTreeSet<String>>, table: &str, cols: &[&str]) -> bool {
    present
        .get(table)
        .is_some_and(|set| cols.iter().all(|col| set.contains(*col)))
}

fn probe_tables(
    store: &T3Store,
    required: &[(&str, &[&str])],
    optional: &[&str],
) -> Result<HashMap<String, BTreeSet<String>>> {
    let mut seen = BTreeSet::new();
    let mut parts = Vec::with_capacity(required.len() + optional.len());
    for (table, _) in required {
        if seen.insert(*table) {
            parts.push(format!(
                "SELECT '{table}' AS tbl, name FROM pragma_table_info('{table}')"
            ));
        }
    }
    for table in optional {
        if seen.insert(*table) {
            parts.push(format!(
                "SELECT '{table}' AS tbl, name FROM pragma_table_info('{table}')"
            ));
        }
    }
    let sql = parts.join(" UNION ALL ");
    let rows = store.query(&sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    let mut present: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in rows {
        if let (Some(tbl), Some(col)) = (row["tbl"].as_str(), row["name"].as_str()) {
            present
                .entry(tbl.to_owned())
                .or_default()
                .insert(col.to_owned());
        }
    }

    let db = store.database();
    for (table, required_cols) in required {
        let Some(cols) = present.get(*table) else {
            bail!(
                "T3 store {} schema mismatch: missing required table {table}",
                db.display()
            );
        };
        let missing: Vec<&str> = required_cols
            .iter()
            .copied()
            .filter(|col| !cols.contains(*col))
            .collect();
        if !missing.is_empty() {
            bail!(
                "T3 store {} schema mismatch: table {table} is missing required column(s): {}",
                db.display(),
                missing.join(", ")
            );
        }
    }
    Ok(present)
}

fn fetch_thread_delegates(
    store: &T3Store,
    thread_id: &str,
    tid_sql: &str,
    environment_id: Option<String>,
    has_runs_join: bool,
    row_limit: usize,
    status_filter: Option<&str>,
) -> Result<ThreadDelegates> {
    let parent_pt_fallback = format!(
        "CASE WHEN s.provider_thread_id IS NOT NULL AND EXISTS (\
           SELECT 1 FROM {PROVIDER_THREADS} AS ppt \
           WHERE ppt.thread_id = s.thread_id AND ppt.provider_thread_id = s.provider_thread_id\
         ) THEN s.provider_thread_id END"
    );
    let (runs_join, parent_pt_expr) = if has_runs_join {
        (
            format!("LEFT JOIN {RUNS} AS r ON r.run_id = s.run_id AND r.thread_id = s.thread_id"),
            format!("coalesce(r.provider_thread_id, {parent_pt_fallback})"),
        )
    } else {
        (String::new(), parent_pt_fallback)
    };
    let status_pred = match status_filter {
        Some(status) => format!(" AND s.status = {}", sql_literal(status)?),
        None => String::new(),
    };

    let sql = format!(
        "SELECT
           (SELECT json_group_array(json_object('status', status, 'origin', origin, 'count', n))
            FROM (
              SELECT status, origin, COUNT(*) AS n
              FROM {SUBAGENTS}
              WHERE thread_id = {tid_sql}
              GROUP BY status, origin
              ORDER BY status, origin
            )) AS summary_rows,
           (SELECT json_group_array(json_object(
              'subagent_id', d.subagent_id,
              'child_thread_id', d.child_thread_id,
              'origin', d.origin,
              'driver', d.driver,
              'provider_instance_id', d.provider_instance_id,
              'status', d.status,
              'started_at', d.started_at,
              'completed_at', d.completed_at,
              'updated_at', d.updated_at,
              'completion_delivery_state', d.completion_delivery_state,
              'child_provider_thread_id', d.child_provider_thread_id,
              'parent_provider_thread_id', d.parent_provider_thread_id,
              'child_exists', d.child_exists,
              'child_title', d.child_title,
              'child_active_provider_thread_id', d.child_active_provider_thread_id,
              'child_deleted', d.child_deleted,
              'child_providers', json(d.child_providers)
            ))
            FROM (
              SELECT
                s.subagent_id,
                s.child_thread_id,
                s.origin,
                s.driver,
                s.provider_instance_id,
                s.status,
                s.started_at,
                s.completed_at,
                s.updated_at,
                s.completion_delivery_state,
                s.provider_thread_id AS child_provider_thread_id,
                {parent_pt_expr} AS parent_provider_thread_id,
                ct.thread_id IS NOT NULL AS child_exists,
                ct.title AS child_title,
                ct.active_provider_thread_id AS child_active_provider_thread_id,
                ct.deleted_at IS NOT NULL AS child_deleted,
                (SELECT json_group_array(json_object(
                   'provider_thread_id', cpt.provider_thread_id,
                   'last_run_ordinal', cpt.last_run_ordinal,
                   'driver', CASE WHEN json_valid(cpt.payload_json) THEN json_extract(cpt.payload_json, '$.nativeThreadRef.driver') END,
                   'native_id', CASE WHEN json_valid(cpt.payload_json) THEN json_extract(cpt.payload_json, '$.nativeThreadRef.nativeId') END
                 ))
                 FROM (
                   SELECT provider_thread_id, last_run_ordinal, payload_json
                   FROM {PROVIDER_THREADS}
                   WHERE thread_id = s.child_thread_id
                   ORDER BY last_run_ordinal DESC, provider_thread_id
                   LIMIT {MAX_PROVIDER_THREADS}
                 ) AS cpt) AS child_providers
              FROM {SUBAGENTS} AS s
              {runs_join}
              LEFT JOIN {THREADS} AS ct
                ON ct.thread_id = s.child_thread_id
              WHERE s.thread_id = {tid_sql}{status_pred}
              ORDER BY
                CASE s.status
                  WHEN 'running' THEN 0
                  WHEN 'queued' THEN 1
                  WHEN 'pending' THEN 1
                  ELSE 2
                END ASC,
                coalesce(
                  strftime('%Y-%m-%dT%H:%M:%fZ', NULLIF(s.started_at, '')),
                  NULLIF(s.started_at, ''),
                  strftime('%Y-%m-%dT%H:%M:%fZ', NULLIF(s.updated_at, '')),
                  NULLIF(s.updated_at, '')
                ) DESC,
                s.subagent_id DESC
              LIMIT {row_limit}
            ) AS d) AS delegates"
    );

    let rows = store.query(&sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    let row = rows
        .first()
        .ok_or_else(|| anyhow!("the T3 store returned no delegate row for thread {thread_id}"))?;
    let summary_val = embedded(row, "summary_rows")?;
    let summary_slice = summary_val
        .as_ref()
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let summary = build_delegate_summary(thread_id, environment_id.clone(), summary_slice);

    let delegates_val = embedded(row, "delegates")?;
    let delegates = parse_delegate_rows(delegates_val.as_ref(), environment_id.as_deref());

    Ok(ThreadDelegates {
        basis: EXCHANGE_BASIS.to_owned(),
        summary,
        delegates,
    })
}

fn delegate_drill_down_command(thread_id: &str, environment_id: Option<String>) -> String {
    let link = T3Thread::new(thread_id.to_owned(), environment_id, String::new()).link;
    format!("tapes exchange --delegates {link}")
}

fn build_delegate_summary(
    thread_id: &str,
    environment_id: Option<String>,
    rows: &[Value],
) -> DelegateSummary {
    let mut total = 0usize;
    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut app_owned = 0usize;
    let mut provider_native = 0usize;
    let mut other_origin = 0usize;

    for row in rows {
        let count = row["count"].as_u64().unwrap_or(0) as usize;
        if count == 0 {
            continue;
        }
        total += count;
        if let Some(status) = row["status"].as_str().filter(|s| !s.is_empty()) {
            *by_status.entry(status.to_owned()).or_insert(0) += count;
        }
        match row["origin"].as_str() {
            Some("app_owned") => app_owned += count,
            Some("provider_native") => provider_native += count,
            _ => other_origin += count,
        }
    }

    DelegateSummary {
        total,
        by_status,
        app_owned,
        provider_native,
        other_origin,
        drill_down_command: delegate_drill_down_command(thread_id, environment_id),
    }
}

fn parse_delegate_rows(
    delegates_val: Option<&Value>,
    environment_id: Option<&str>,
) -> Vec<ExchangeDelegate> {
    delegates_val
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let subagent_id = non_empty_str(&row["subagent_id"])?;
            let origin = row["origin"].as_str().unwrap_or_default().to_owned();
            let native_lineage = origin == "provider_native";
            let status = row["status"].as_str().unwrap_or_default().to_owned();
            let updated_at = row["updated_at"].as_str().unwrap_or_default().to_owned();
            let child_thread_id = non_empty_str(&row["child_thread_id"]);
            let child_exists = row["child_exists"].as_i64().is_some_and(|flag| flag != 0);
            let child_active = non_empty_str(&row["child_active_provider_thread_id"]);
            let child_providers = parse_embedded_array(&row["child_providers"]);
            let child_native_sessions =
                parse_native_sessions(child_providers.as_ref(), child_active.as_deref());
            let child_resolved = child_exists || !child_native_sessions.is_empty();

            let (child_link, child_title, child_deleted) = match (&child_thread_id, child_resolved)
            {
                (Some(cid), true) => {
                    let title = non_empty_str(&row["child_title"]);
                    let link = T3Thread::new(
                        cid.clone(),
                        environment_id.map(str::to_owned),
                        title.clone().unwrap_or_default(),
                    )
                    .link;
                    let deleted = row["child_deleted"]
                        .as_i64()
                        .is_some_and(|flag| flag != 0)
                        .then_some(true);
                    (Some(link), title, deleted)
                }
                _ => (None, None, None),
            };

            let child_provider_thread_id = non_empty_str(&row["child_provider_thread_id"]);
            let parent_provider_thread_id = non_empty_str(&row["parent_provider_thread_id"]);
            // Avoid echoing a parent_provider_thread_id as child_provider_thread_id when a legacy row stored the parent id there.
            let child_provider_thread_id = child_provider_thread_id
                .filter(|cid| Some(cid) != parent_provider_thread_id.as_ref());

            Some(ExchangeDelegate {
                subagent_id,
                child_thread_id,
                origin,
                native_lineage,
                driver: non_empty_str(&row["driver"]),
                provider_instance_id: non_empty_str(&row["provider_instance_id"]),
                status,
                started_at: non_empty_str(&row["started_at"]),
                completed_at: non_empty_str(&row["completed_at"]),
                updated_at,
                completion_delivery_state: non_empty_str(&row["completion_delivery_state"]),
                parent_provider_thread_id,
                child_provider_thread_id,
                child_link,
                child_title,
                child_deleted,
                child_native_sessions: if child_resolved {
                    child_native_sessions
                } else {
                    Vec::new()
                },
            })
        })
        .collect()
}

fn resolve_bound(store: &T3Store, thread_id: &str, flag: &str, raw: &str) -> Result<BoundAnchor> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "{flag} cannot be empty");
    let tid_sql = sql_literal(thread_id)?;
    let val_sql = sql_literal(trimmed)?;
    let sql = format!(
        "SELECT message_id, created_at, coalesce(strftime('%Y-%m-%dT%H:%M:%fZ', created_at), created_at) AS norm_ts \
         FROM {MESSAGES} WHERE thread_id = {tid_sql} AND message_id = {val_sql} LIMIT 1"
    );
    let rows = store.query(&sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    if let Some(row) = rows.first() {
        if let (Some(message_id), Some(created_at), Some(norm_ts)) = (
            row["message_id"].as_str(),
            row["created_at"].as_str(),
            row["norm_ts"].as_str(),
        ) {
            return Ok(BoundAnchor::Message {
                norm_ts: norm_ts.to_owned(),
                created_at: created_at.to_owned(),
                message_id: message_id.to_owned(),
            });
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let norm_ts = dt
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        return Ok(BoundAnchor::Timestamp { norm_ts });
    }
    bail!(
        "{flag} `{trimmed}` is neither a message_id in T3 thread {thread_id} nor an RFC 3339 timestamp"
    );
}

fn bound_after(from: &BoundAnchor, to: &BoundAnchor) -> bool {
    match (from, to) {
        (
            BoundAnchor::Message {
                norm_ts: fa,
                message_id: fm,
                ..
            },
            BoundAnchor::Message {
                norm_ts: ta,
                message_id: tm,
                ..
            },
        ) => (fa, fm) > (ta, tm),
        (BoundAnchor::Message { norm_ts: fa, .. }, BoundAnchor::Timestamp { norm_ts: ta })
        | (BoundAnchor::Timestamp { norm_ts: fa }, BoundAnchor::Message { norm_ts: ta, .. })
        | (BoundAnchor::Timestamp { norm_ts: fa }, BoundAnchor::Timestamp { norm_ts: ta }) => {
            fa > ta
        }
    }
}

fn build_exchange_query(
    tid_sql: &str,
    prompts: usize,
    turn_chars: usize,
    from: Option<&BoundAnchor>,
    to: Option<&BoundAnchor>,
) -> Result<String> {
    let mut range_preds = Vec::new();
    if let Some(anchor) = from {
        range_preds.push(match anchor {
            BoundAnchor::Message {
                created_at,
                message_id,
                ..
            } => format!(
                "(created_at, message_id) >= ({}, {})",
                sql_literal(created_at)?,
                sql_literal(message_id)?
            ),
            BoundAnchor::Timestamp { norm_ts } => {
                format!(
                    "coalesce(strftime('%Y-%m-%dT%H:%M:%fZ', created_at), created_at) >= {}",
                    sql_literal(norm_ts)?
                )
            }
        });
    }
    if let Some(anchor) = to {
        range_preds.push(match anchor {
            BoundAnchor::Message {
                created_at,
                message_id,
                ..
            } => format!(
                "(created_at, message_id) <= ({}, {})",
                sql_literal(created_at)?,
                sql_literal(message_id)?
            ),
            BoundAnchor::Timestamp { norm_ts } => {
                format!(
                    "coalesce(strftime('%Y-%m-%dT%H:%M:%fZ', created_at), created_at) <= {}",
                    sql_literal(norm_ts)?
                )
            }
        });
    }
    let range_where = if range_preds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", range_preds.join(" AND "))
    };
    let win_order = if from.is_some() {
        "ORDER BY created_at ASC, message_id ASC"
    } else {
        "ORDER BY created_at DESC, message_id DESC"
    };

    let msg_fields = |alias: &str| {
        let text_expr = if turn_chars == 0 {
            "''".to_owned()
        } else {
            format!(
                "substr(CASE WHEN json_type({alias}.payload_json, '$.text') = 'text' THEN json_extract({alias}.payload_json, '$.text') ELSE '' END, 1, {turn_chars})"
            )
        };
        format!(
            "CASE WHEN json_valid({alias}.payload_json) THEN json_object(\
              'created_by', CASE WHEN json_type({alias}.payload_json, '$.createdBy') = 'text' THEN json_extract({alias}.payload_json, '$.createdBy') END,\
              'creation_source', CASE WHEN json_type({alias}.payload_json, '$.creationSource') = 'text' THEN json_extract({alias}.payload_json, '$.creationSource') END,\
              'sender_thread_id', CASE WHEN json_type({alias}.payload_json, '$.senderThreadId') = 'text' AND json_extract({alias}.payload_json, '$.senderThreadId') != '' THEN json_extract({alias}.payload_json, '$.senderThreadId') END,\
              'scheduled_task_id', CASE WHEN json_type({alias}.payload_json, '$.scheduledTaskId') = 'text' AND json_extract({alias}.payload_json, '$.scheduledTaskId') != '' THEN json_extract({alias}.payload_json, '$.scheduledTaskId') END,\
              'delegated_completion', CASE WHEN json_type({alias}.payload_json, '$.delegatedCompletion') IS NULL OR json_type({alias}.payload_json, '$.delegatedCompletion') = 'null' THEN NULL ELSE substr(json_extract({alias}.payload_json, '$.delegatedCompletion'), 1, {MAX_METADATA_JSON_CHARS}) END,\
              'notification', CASE WHEN json_type({alias}.payload_json, '$.notification') IS NULL OR json_type({alias}.payload_json, '$.notification') = 'null' THEN NULL ELSE substr(json_extract({alias}.payload_json, '$.notification'), 1, {MAX_METADATA_JSON_CHARS}) END,\
              'text', {text_expr},\
              'text_chars', CASE WHEN json_type({alias}.payload_json, '$.text') = 'text' THEN length(json_extract({alias}.payload_json, '$.text')) ELSE 0 END\
            ) END"
        )
    };
    let prompt_fields = msg_fields("pm");
    let assistant_fields = msg_fields("am");
    let later_fields = msg_fields("lm");

    Ok(format!(
        "WITH
          user_meta AS MATERIALIZED (
            SELECT
              message_id,
              created_at,
              CASE WHEN json_valid(payload_json) THEN
                json_extract(
                  payload_json,
                  '$.createdBy',
                  '$.creationSource',
                  '$.senderThreadId',
                  '$.scheduledTaskId',
                  '$.delegatedCompletion',
                  '$.notification'
                )
              END AS meta
            FROM {MESSAGES}
            WHERE thread_id = {tid_sql} AND role = 'user'
          ),
          labeled AS MATERIALIZED (
            SELECT
              message_id,
              created_at,
              meta IS NOT NULL AS valid_json,
              CASE WHEN typeof(json_extract(meta, '$[0]')) = 'text' THEN json_extract(meta, '$[0]') END AS cb,
              CASE WHEN typeof(json_extract(meta, '$[1]')) = 'text' THEN json_extract(meta, '$[1]') END AS cs,
              CASE
                WHEN meta IS NULL OR typeof(json_extract(meta, '$[0]')) != 'text' THEN 'unrecorded'
                WHEN json_extract(meta, '$[0]') = 'user'
                  AND json_extract(meta, '$[1]') IN ('web', 'mobile')
                  AND (json_extract(meta, '$[2]') IS NULL OR json_extract(meta, '$[2]') = '')
                  AND (json_extract(meta, '$[3]') IS NULL OR json_extract(meta, '$[3]') = '')
                  AND json_extract(meta, '$[4]') IS NULL
                  AND json_extract(meta, '$[5]') IS NULL THEN 'operator'
                WHEN json_extract(meta, '$[0]') = 'user' AND json_extract(meta, '$[1]') = 'server' THEN 'user_server'
                WHEN json_extract(meta, '$[0]') = 'agent' THEN 'agent'
                ELSE 'other'
              END AS bucket
            FROM user_meta
          ),
          op_rows AS MATERIALIZED (
            SELECT message_id, created_at,
                   LEAD(created_at) OVER seq AS stop_at,
                   LEAD(message_id) OVER seq AS stop_id
            FROM labeled
            WHERE bucket = 'operator'
            WINDOW seq AS (ORDER BY created_at, message_id)
          ),
          filtered_ops AS MATERIALIZED (
            SELECT * FROM op_rows
            {range_where}
          ),
          index_ops AS MATERIALIZED (
            SELECT message_id, created_at
            FROM op_rows
            ORDER BY created_at DESC, message_id DESC
            LIMIT {OPERATOR_INDEX_ROWS}
          ),
          win_ops AS MATERIALIZED (
            SELECT * FROM filtered_ops
            {win_order}
            LIMIT {prompts}
          ),
          win_bounds AS MATERIALIZED (
            SELECT
              w.message_id AS prompt_id,
              w.created_at AS prompt_at, w.stop_at, w.stop_id,
              (
                SELECT nu.created_at
                FROM {MESSAGES} AS nu
                WHERE nu.thread_id = {tid_sql}
                  AND +nu.role = 'user'
                  AND (nu.created_at, nu.message_id) > (w.created_at, w.message_id)
                ORDER BY nu.created_at ASC, nu.message_id ASC
                LIMIT 1
              ) AS next_u_at,
              (
                SELECT nu.message_id
                FROM {MESSAGES} AS nu
                WHERE nu.thread_id = {tid_sql}
                  AND +nu.role = 'user'
                  AND (nu.created_at, nu.message_id) > (w.created_at, w.message_id)
                ORDER BY nu.created_at ASC, nu.message_id ASC
                LIMIT 1
              ) AS next_u_id
            FROM win_ops AS w
          ),
          win_pairs AS MATERIALIZED (
            SELECT
              wb.prompt_id,
              wb.prompt_at,
              (
                SELECT a.message_id
                FROM {MESSAGES} AS a
                WHERE a.thread_id = {tid_sql}
                  AND a.role = 'assistant'
                  AND (a.created_at, a.message_id) > (wb.prompt_at, wb.prompt_id)
                  AND (wb.next_u_at IS NULL OR (a.created_at, a.message_id) < (wb.next_u_at, wb.next_u_id))
                ORDER BY a.created_at DESC, a.message_id DESC
                LIMIT 1
              ) AS assistant_id,
              (
                SELECT a.message_id FROM {MESSAGES} AS a
                WHERE a.thread_id = {tid_sql} AND a.role = 'assistant'
                  AND (a.created_at, a.message_id) > (wb.next_u_at, wb.next_u_id)
                  AND (wb.stop_at IS NULL OR (a.created_at, a.message_id) < (wb.stop_at, wb.stop_id))
                ORDER BY a.created_at DESC, a.message_id DESC LIMIT 1
              ) AS later_id,
              (
                SELECT json_group_object(origin, n) FROM (
                  SELECT coalesce(cb,'unrecorded') || '/' || coalesce(cs,'unrecorded') AS origin,
                         COUNT(*) AS n
                  FROM labeled
                  WHERE (created_at, message_id) >= (wb.next_u_at, wb.next_u_id)
                    AND (wb.stop_at IS NULL OR (created_at, message_id) < (wb.stop_at, wb.stop_id))
                  GROUP BY origin
                )
              ) AS origins
            FROM win_bounds AS wb
          )
        SELECT
          (SELECT json_object(
             'thread_id', thread_id,
             'title', title,
             'default_provider', default_provider,
             'active_provider_thread_id', active_provider_thread_id,
             'deleted', deleted_at IS NOT NULL
           )
           FROM {THREADS} WHERE thread_id = {tid_sql}) AS thread,
          (SELECT json_group_array(json_object(
             'provider_thread_id', provider_thread_id,
             'last_run_ordinal', last_run_ordinal,
             'driver', CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.nativeThreadRef.driver') END,
             'native_id', CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.nativeThreadRef.nativeId') END
           ))
           FROM (
             SELECT provider_thread_id, last_run_ordinal, payload_json
             FROM {PROVIDER_THREADS}
             WHERE thread_id = {tid_sql}
             ORDER BY last_run_ordinal DESC, provider_thread_id
             LIMIT {MAX_PROVIDER_THREADS}
           )) AS providers,
          (SELECT json_object(
             'total_messages', (SELECT COUNT(*) FROM {MESSAGES} WHERE thread_id = {tid_sql}),
             'user_role_messages', COUNT(*),
             'operator', coalesce(SUM(CASE WHEN bucket = 'operator' THEN 1 ELSE 0 END), 0),
             'user_server', coalesce(SUM(CASE WHEN bucket = 'user_server' THEN 1 ELSE 0 END), 0),
             'agent', coalesce(SUM(CASE WHEN bucket = 'agent' THEN 1 ELSE 0 END), 0),
             'unrecorded', coalesce(SUM(CASE WHEN bucket = 'unrecorded' THEN 1 ELSE 0 END), 0),
             'other', coalesce(SUM(CASE WHEN bucket = 'other' THEN 1 ELSE 0 END), 0),
             'invalid_json', coalesce(SUM(CASE WHEN valid_json = 0 THEN 1 ELSE 0 END), 0),
             'operator_in_range', (SELECT COUNT(*) FROM filtered_ops)
           ) FROM labeled) AS counts,
          (SELECT json_group_array(json_object('key', origin_key, 'count', n))
           FROM (
             SELECT coalesce(cb, 'unrecorded') || '/' || coalesce(cs, 'unrecorded') AS origin_key,
                    COUNT(*) AS n
             FROM labeled
             GROUP BY origin_key
             ORDER BY origin_key
           )) AS user_role_by_origin,
          (SELECT json_group_array(json_object(
             'message_id', m.message_id,
             'created_at', m.created_at,
             'text', substr(
               CASE WHEN json_valid(m.payload_json) AND json_type(m.payload_json, '$.text') = 'text'
                 THEN json_extract(m.payload_json, '$.text')
                 ELSE ''
               END,
               1,
               {SNIPPET_SQL_FETCH_CHARS}
             ),
             'text_chars', CASE WHEN json_valid(m.payload_json) AND json_type(m.payload_json, '$.text') = 'text'
               THEN length(json_extract(m.payload_json, '$.text'))
               ELSE 0
             END
           ))
           FROM (SELECT * FROM index_ops ORDER BY created_at ASC, message_id ASC) AS i
           JOIN {MESSAGES} AS m ON m.thread_id = {tid_sql} AND m.message_id = i.message_id) AS prompt_index,
          (SELECT json_group_array(json_object(
             'prompt_id', wp.prompt_id,
             'prompt_created_at', pm.created_at,
             'prompt_fields', {prompt_fields},
             'assistant_id', wp.assistant_id,
             'assistant_created_at', am.created_at,
             'assistant_fields', CASE WHEN am.message_id IS NOT NULL THEN {assistant_fields} END,
             'origins', json(wp.origins),
             'later_id', wp.later_id,
             'later_created_at', lm.created_at,
             'later_fields', CASE WHEN lm.message_id IS NOT NULL THEN {later_fields} END
           ))
           FROM (SELECT * FROM win_pairs ORDER BY prompt_at ASC, prompt_id ASC) AS wp
           JOIN {MESSAGES} AS pm ON pm.thread_id = {tid_sql} AND pm.message_id = wp.prompt_id
           LEFT JOIN {MESSAGES} AS am ON am.thread_id = {tid_sql} AND am.message_id = wp.assistant_id
           LEFT JOIN {MESSAGES} AS lm ON lm.thread_id = {tid_sql} AND lm.message_id = wp.later_id) AS pairs"
    ))
}

/// Look up turn_items for the small bounded set of selected message IDs.
/// Omits `ORDER BY ordinal` in SQL so SQLite always picks
/// `orchestration_v2_projection_turn_items_message_ordinal_idx`, and sorts by
/// ordinal in memory.
fn fetch_turn_items(
    store: &T3Store,
    tid_sql: &str,
    ids: &BTreeSet<String>,
) -> Result<HashMap<String, TurnItemMeta>> {
    let mut literals = Vec::with_capacity(ids.len());
    for id in ids {
        literals.push(sql_literal(id)?);
    }
    let in_list = literals.join(", ");
    let sql = format!(
        "SELECT
           json_extract(payload_json, '$.messageId') AS message_id,
           ordinal,
           provider_thread_id,
           provider_turn_id,
           CASE WHEN json_type(payload_json, '$.inputIntent') = 'text'
             THEN json_extract(payload_json, '$.inputIntent') END AS input_intent,
           json_extract(payload_json, '$.nativeItemRef') AS native_item_ref
         FROM {TURN_ITEMS}
         WHERE thread_id = {tid_sql}
           AND type IN ('user_message', 'assistant_message')
           AND json_valid(payload_json)
           AND json_extract(payload_json, '$.messageId') IN ({in_list})"
    );
    let rows = store.query(&sql, MAX_EXCHANGE_SQLITE_BYTES)?;
    let mut grouped: HashMap<String, Vec<TurnItemMeta>> = HashMap::new();
    for row in rows {
        let Some(message_id) = row["message_id"].as_str() else {
            continue;
        };
        let ordinal = row["ordinal"].as_i64().unwrap_or(i64::MAX);
        let native_item_ref = parse_native_item_ref(&row["native_item_ref"]);
        grouped
            .entry(message_id.to_owned())
            .or_default()
            .push(TurnItemMeta {
                ordinal,
                provider_thread_id: non_empty_str(&row["provider_thread_id"]),
                provider_turn_id: non_empty_str(&row["provider_turn_id"]),
                input_intent: non_empty_str(&row["input_intent"]),
                native_item_ref,
            });
    }
    let mut out = HashMap::with_capacity(grouped.len());
    for (message_id, mut list) in grouped {
        list.sort_by_key(|item| item.ordinal);
        let mut merged = TurnItemMeta::default();
        for item in list {
            if merged.provider_thread_id.is_none() {
                merged.provider_thread_id = item.provider_thread_id;
            }
            if merged.provider_turn_id.is_none() {
                merged.provider_turn_id = item.provider_turn_id;
            }
            if merged.input_intent.is_none() {
                merged.input_intent = item.input_intent;
            }
            if merged.native_item_ref.is_none() {
                merged.native_item_ref = item.native_item_ref;
            }
        }
        out.insert(message_id, merged);
    }
    Ok(out)
}

fn parse_native_item_ref(value: &Value) -> Option<NativeItemRef> {
    let parsed = match value {
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok()?,
        Value::Object(_) => value.clone(),
        _ => return None,
    };
    let obj = parsed.as_object()?;
    let driver = obj
        .get("driver")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let native_id = obj
        .get("nativeId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let strength = obj
        .get("strength")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if driver.is_none() && native_id.is_none() && strength.is_none() {
        return None;
    }
    Some(NativeItemRef {
        driver,
        native_id,
        strength,
    })
}

fn apply_turn_item_meta(msg: &mut ExchangeMessage, meta: &TurnItemMeta, include_intent: bool) {
    if include_intent {
        msg.input_intent.clone_from(&meta.input_intent);
    }
    msg.provider_thread_id.clone_from(&meta.provider_thread_id);
    msg.provider_turn_id.clone_from(&meta.provider_turn_id);
    msg.native_item_ref.clone_from(&meta.native_item_ref);
}

fn parse_thread(
    thread_id: &str,
    environment_id: Option<String>,
    thread_val: Option<&Value>,
    providers_val: Option<&Value>,
) -> (ExchangeThread, Option<String>) {
    let title = thread_val
        .and_then(|v| v["title"].as_str())
        .unwrap_or_default()
        .to_owned();
    let default_provider = thread_val.and_then(|v| non_empty_str(&v["default_provider"]));
    let active_provider_thread_id =
        thread_val.and_then(|v| non_empty_str(&v["active_provider_thread_id"]));
    let deleted = thread_val
        .and_then(|v| v["deleted"].as_i64())
        .is_some_and(|flag| flag != 0);

    let native_sessions =
        parse_native_sessions(providers_val, active_provider_thread_id.as_deref());

    let native_command =
        native_sessions
            .iter()
            .find_map(|s| match (s.harness.as_deref(), s.native_id.as_deref()) {
                (Some(harness), Some(native_id)) => Some(format!(
                    "tapes show {native_id} --harness {harness} --turns 0..10"
                )),
                _ => None,
            });

    let link = T3Thread::new(thread_id.to_owned(), environment_id.clone(), title.clone()).link;
    (
        ExchangeThread {
            thread_id: thread_id.to_owned(),
            environment_id,
            link,
            title,
            default_provider,
            active_provider_thread_id,
            deleted,
            native_sessions,
        },
        native_command,
    )
}

fn parse_native_sessions(
    providers_val: Option<&Value>,
    active_provider_thread_id: Option<&str>,
) -> Vec<ExchangeNativeSession> {
    let mut native_sessions: Vec<ExchangeNativeSession> = providers_val
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let provider_thread_id = non_empty_str(&row["provider_thread_id"])?;
            let driver = non_empty_str(&row["driver"]);
            let harness = driver.as_deref().and_then(harness_of).map(str::to_owned);
            let native_id = non_empty_str(&row["native_id"]).map(|raw| match harness.as_deref() {
                Some(h) => native_session_id(h, &raw),
                None => raw,
            });
            let last_run_ordinal = row["last_run_ordinal"].as_i64();
            let active = active_provider_thread_id == Some(provider_thread_id.as_str());
            Some(ExchangeNativeSession {
                provider_thread_id,
                driver,
                harness,
                native_id,
                last_run_ordinal,
                active,
            })
        })
        .collect();

    // Put active provider session first, preserving last_run_ordinal DESC order among the rest.
    native_sessions.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.last_run_ordinal.cmp(&a.last_run_ordinal))
            .then_with(|| a.provider_thread_id.cmp(&b.provider_thread_id))
    });
    native_sessions
}

fn parse_counts(counts_val: &Value, origins_val: Option<Value>) -> ExchangeCounts {
    let mut user_role_by_origin = BTreeMap::new();
    if let Some(arr) = origins_val.as_ref().and_then(Value::as_array) {
        for item in arr {
            if let (Some(key), Some(count)) = (item["key"].as_str(), item["count"].as_u64()) {
                user_role_by_origin.insert(key.to_owned(), count as usize);
            }
        }
    }
    let total_messages = counts_val["total_messages"].as_u64().unwrap_or(0) as usize;
    let user_role_messages = counts_val["user_role_messages"].as_u64().unwrap_or(0) as usize;
    ExchangeCounts {
        total_messages,
        non_user_messages: total_messages.saturating_sub(user_role_messages),
        user_role_messages,
        operator: counts_val["operator"].as_u64().unwrap_or(0) as usize,
        user_server: counts_val["user_server"].as_u64().unwrap_or(0) as usize,
        agent: counts_val["agent"].as_u64().unwrap_or(0) as usize,
        unrecorded: counts_val["unrecorded"].as_u64().unwrap_or(0) as usize,
        other: counts_val["other"].as_u64().unwrap_or(0) as usize,
        invalid_json: counts_val["invalid_json"].as_u64().unwrap_or(0) as usize,
        user_role_by_origin,
    }
}

fn parse_index_rows(index_val: Option<&Value>) -> Vec<OperatorIndexEntry> {
    index_val
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let message_id = row["message_id"].as_str()?.to_owned();
            let created_at = row["created_at"].as_str()?.to_owned();
            let raw_text = row["text"].as_str().unwrap_or_default();
            let total_chars = row["text_chars"].as_u64().unwrap_or(0) as usize;
            let (snippet, truncated) =
                compact_snippet(raw_text, total_chars, OPERATOR_INDEX_SNIPPET_CHARS);
            Some(OperatorIndexEntry {
                message_id,
                created_at,
                input_intent: None,
                snippet,
                snippet_truncated: truncated.then_some(true),
            })
        })
        .collect()
}

fn compact_snippet(raw: &str, total_chars: usize, max_chars: usize) -> (String, bool) {
    let mut collapsed = String::new();
    let mut count = 0usize;
    let mut in_space = true;
    let mut truncated = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !in_space {
                in_space = true;
            }
            continue;
        }
        if in_space && !collapsed.is_empty() {
            if count >= max_chars {
                truncated = true;
                break;
            }
            collapsed.push(' ');
            count += 1;
        }
        in_space = false;
        if count >= max_chars {
            truncated = true;
            break;
        }
        collapsed.push(ch);
        count += 1;
    }
    if total_chars > raw.chars().count() {
        truncated = true;
    }
    (collapsed, truncated)
}

fn parse_exchange_pairs(pairs_val: Option<&Value>, turn_chars: usize) -> Vec<ExchangePair> {
    pairs_val
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let prompt_id = row["prompt_id"].as_str()?.to_owned();
            let prompt_created_at = row["prompt_created_at"].as_str()?.to_owned();
            let prompt_fields = parse_embedded_object(&row["prompt_fields"]);
            let prompt = build_message(
                prompt_id,
                "user",
                Some("operator"),
                prompt_created_at,
                prompt_fields.as_ref(),
                turn_chars,
            );
            let read_assistant = |prefix: &str| {
                row[format!("{prefix}_id")].as_str().map(|assistant_id| {
                    let created_at = row[format!("{prefix}_created_at")]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let fields = parse_embedded_object(&row[format!("{prefix}_fields")]);
                    build_message(
                        assistant_id.to_owned(),
                        "assistant",
                        None,
                        created_at,
                        fields.as_ref(),
                        turn_chars,
                    )
                })
            };
            Some(ExchangePair {
                prompt,
                assistant: read_assistant("assistant"),
                later_assistant: read_assistant("later"),
                intervening_by_origin: row["origins"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_u64()? as usize)))
                    .collect(),
            })
        })
        .collect()
}

fn build_message(
    message_id: String,
    role: &str,
    classification: Option<&str>,
    created_at: String,
    fields: Option<&Value>,
    turn_chars: usize,
) -> ExchangeMessage {
    let text_raw = fields.and_then(|v| v["text"].as_str()).unwrap_or_default();
    let original_chars = fields
        .and_then(|v| v["text_chars"].as_u64())
        .map(|n| n as usize)
        .unwrap_or_else(|| text_raw.chars().count());
    let (text, text_truncated, text_chars) = if original_chars > turn_chars {
        let capped: String = text_raw.chars().take(turn_chars).collect();
        (capped, Some(true), Some(original_chars))
    } else {
        (text_raw.to_owned(), None, None)
    };

    let delegated_completion =
        fields.and_then(|v| parse_optional_json_field(&v["delegated_completion"]));
    let notification = fields.and_then(|v| parse_optional_json_field(&v["notification"]));

    ExchangeMessage {
        message_id,
        role: role.to_owned(),
        classification: classification.map(str::to_owned),
        created_at,
        created_by: fields.and_then(|v| non_empty_str(&v["created_by"])),
        creation_source: fields.and_then(|v| non_empty_str(&v["creation_source"])),
        input_intent: None,
        sender_thread_id: fields.and_then(|v| non_empty_str(&v["sender_thread_id"])),
        scheduled_task_id: fields.and_then(|v| non_empty_str(&v["scheduled_task_id"])),
        delegated_completion,
        notification,
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: None,
        text,
        text_truncated,
        text_chars,
    }
}

fn parse_optional_json_field(val: &Value) -> Option<Value> {
    match val {
        Value::Null => None,
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(|v| !v.is_null())
            .or_else(|| (!raw.is_empty()).then(|| Value::String(raw.clone()))),
        other => Some(other.clone()),
    }
}

fn parse_embedded_object(val: &Value) -> Option<Value> {
    match val {
        Value::String(raw) => serde_json::from_str(raw).ok(),
        Value::Object(_) => Some(val.clone()),
        _ => None,
    }
}

fn parse_embedded_array(val: &Value) -> Option<Value> {
    match val {
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_array),
        Value::Array(_) => Some(val.clone()),
        _ => None,
    }
}

fn enforce_byte_budget(
    view: &mut ExchangeView,
    max_bytes: usize,
    forward_window: bool,
) -> Result<()> {
    finalize_truncation(view);
    if serde_json::to_vec(view)?.len() <= max_bytes {
        return Ok(());
    }

    // If delegates are present and pushing us over max_bytes, hold them aside
    // while sizing the exchange window, then binary-search the leading
    // highest-priority prefix (active first, newest first) that fits the
    // remaining budget in O(log N) serializations. When any active delegate is
    // present, reserve a bounded floor so verbose exchanges cannot starve
    // active running delegates down to zero.
    let held_delegates = view
        .delegates
        .as_mut()
        .filter(|list| !list.is_empty())
        .map(std::mem::take);
    let has_active_delegates = held_delegates.as_ref().is_some_and(|list| {
        list.iter()
            .any(|delegate| matches!(delegate.status.as_str(), "running" | "queued" | "pending"))
    });
    let exchange_budget = if has_active_delegates {
        let floor = (max_bytes / 4).min(16 * 1024);
        max_bytes.saturating_sub(floor)
    } else {
        max_bytes
    };

    // Reserve the operator exchange before any optional handoff metadata.
    if view.provider_handoff.is_some() && serde_json::to_vec(view)?.len() > exchange_budget {
        view.provider_handoff = None;
        view.truncation.handoff_omitted_by_byte_budget = true;
        view.truncation.max_bytes_capped = true;
    }

    // 1. Shrink message texts progressively while serialized JSON exceeds exchange_budget.
    loop {
        finalize_truncation(view);
        let size = serde_json::to_vec(view)?.len();
        if size <= exchange_budget {
            break;
        }
        let max_len = view
            .exchanges
            .iter()
            .flat_map(|pair| {
                std::iter::once(&pair.prompt)
                    .chain(&pair.assistant)
                    .chain(&pair.later_assistant)
            })
            .map(|m| m.text.chars().count())
            .max()
            .unwrap_or(0);
        if max_len == 0 {
            break;
        }
        let next_cap = if max_len <= 16 { 0 } else { max_len / 2 };
        view.truncation.max_bytes_capped = true;
        for pair in &mut view.exchanges {
            cap_message_text(&mut pair.prompt, next_cap);
            for assistant in pair.assistant.iter_mut().chain(&mut pair.later_assistant) {
                cap_message_text(assistant, next_cap);
            }
        }
    }

    // 2. If still over exchange_budget with zero-length message texts, drop excess pairs.
    while !view.exchanges.is_empty() {
        finalize_truncation(view);
        let size = serde_json::to_vec(view)?.len();
        if size <= exchange_budget {
            break;
        }
        view.truncation.max_bytes_capped = true;
        view.truncation.omitted_by_byte_budget += 1;
        if forward_window {
            view.exchanges.pop();
            view.window.omitted_after += 1;
        } else {
            view.exchanges.remove(0);
            view.window.omitted_before += 1;
        }
        view.window.prompts_returned = view.exchanges.len();
    }

    // 3. Fit as many leading (active-first, newest-first) delegates as possible within max_bytes.
    if let Some(all_delegates) = held_delegates {
        let pre_omitted = view.truncation.delegates_omitted_by_byte_budget;
        let total = all_delegates.len();
        let mut lo = 0usize;
        let mut hi = total;
        let mut best = 0usize;
        let prev_capped = view.truncation.max_bytes_capped;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let omitted = pre_omitted + (total - mid);
            view.delegates = Some(all_delegates[..mid].to_vec());
            view.truncation.delegates_omitted_by_byte_budget = omitted;
            view.truncation.max_bytes_capped = prev_capped || omitted > 0;
            finalize_truncation(view);
            if serde_json::to_vec(view)?.len() <= max_bytes {
                best = mid;
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }
        let omitted = pre_omitted + (total - best);
        view.delegates = Some(all_delegates[..best].to_vec());
        view.truncation.delegates_omitted_by_byte_budget = omitted;
        view.truncation.max_bytes_capped = prev_capped || omitted > 0;
    }

    // 4. Final check: if even the envelope exceeds max_bytes, mark explicitly.
    finalize_truncation(view);
    if serde_json::to_vec(view)?.len() > max_bytes {
        view.truncation.max_bytes_exceeded = true;
        view.truncated = true;
    }
    Ok(())
}

fn cap_message_text(msg: &mut ExchangeMessage, limit: usize) {
    let current = msg.text.chars().count();
    if current <= limit {
        return;
    }
    let original = msg.text_chars.unwrap_or(current);
    msg.text = msg.text.chars().take(limit).collect();
    msg.text_truncated = Some(true);
    msg.text_chars = Some(original);
}

fn finalize_truncation(view: &mut ExchangeView) {
    view.truncation.window_omitted = view.window.omitted_before + view.window.omitted_after;
    let mut cut_messages = 0usize;
    for pair in &view.exchanges {
        if pair.prompt.text_truncated == Some(true) {
            cut_messages += 1;
        }
        cut_messages += pair
            .assistant
            .iter()
            .chain(&pair.later_assistant)
            .filter(|a| a.text_truncated == Some(true))
            .count();
    }
    view.truncation.turn_chars_truncated = cut_messages;
    view.truncated = !view.truncation.is_empty();
}

fn embedded(row: &Value, column: &str) -> Result<Option<Value>> {
    match &row[column] {
        Value::Null => Ok(None),
        Value::String(cell) => serde_json::from_str(cell)
            .with_context(|| format!("the T3 store returned an invalid {column} column"))
            .map(Some),
        other => Ok(Some(other.clone())),
    }
}

fn non_empty_str(val: &Value) -> Option<String> {
    val.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_delegate(id: &str, status: &str, started_at: &str) -> ExchangeDelegate {
        ExchangeDelegate {
            subagent_id: id.to_owned(),
            child_thread_id: Some(format!("child-{id}")),
            origin: "app_owned".to_owned(),
            native_lineage: false,
            driver: Some("codex".to_owned()),
            provider_instance_id: Some("codex".to_owned()),
            status: status.to_owned(),
            started_at: Some(started_at.to_owned()),
            completed_at: (status != "running").then(|| started_at.to_owned()),
            updated_at: started_at.to_owned(),
            completion_delivery_state: None,
            parent_provider_thread_id: Some("pt-parent".to_owned()),
            child_provider_thread_id: Some(format!("pt-{id}")),
            child_link: Some(format!("t3-thread://v1/child-{id}")),
            child_title: Some(format!("Worker {id} with padding text to occupy budget")),
            child_deleted: None,
            child_native_sessions: Vec::new(),
        }
    }

    fn sample_view(delegates: Vec<ExchangeDelegate>, max_bytes: usize) -> ExchangeView {
        let mut by_status = BTreeMap::new();
        for d in &delegates {
            *by_status.entry(d.status.clone()).or_insert(0) += 1;
        }
        let total = delegates.len();
        ExchangeView {
            schema: EXCHANGE_SCHEMA.to_owned(),
            basis: EXCHANGE_BASIS.to_owned(),
            read_at: DateTime::parse_from_rfc3339("2026-06-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            database: PathBuf::from("/tmp/statev2.sqlite"),
            caveat: "mutable host read model".to_owned(),
            native_command: None,
            thread: ExchangeThread {
                thread_id: "thread-1".to_owned(),
                environment_id: None,
                link: "t3-thread://v1/thread-1".to_owned(),
                title: "Test Thread".to_owned(),
                default_provider: Some("codex".to_owned()),
                active_provider_thread_id: Some("pt-parent".to_owned()),
                deleted: false,
                native_sessions: Vec::new(),
            },
            counts: ExchangeCounts::default(),
            window: ExchangeWindow {
                prompts_requested: 0,
                prompts_returned: 0,
                operator_prompts_in_range: 0,
                omitted_before: 0,
                omitted_after: 0,
                from: None,
                to: None,
                delegate_status: None,
                turn_chars: DEFAULT_TURN_CHARS,
                max_bytes,
            },
            truncated: false,
            truncation: ExchangeTruncation::default(),
            operator_index: Vec::new(),
            provider_handoff: None,
            exchanges: Vec::new(),
            delegates_summary: Some(DelegateSummary {
                total,
                by_status,
                app_owned: total,
                provider_native: 0,
                other_origin: 0,
                drill_down_command: "tapes exchange --delegates t3-thread://v1/thread-1".to_owned(),
            }),
            delegates: Some(delegates),
        }
    }

    #[test]
    fn options_validate_rejects_empty_and_control_delegate_status() {
        let ok = ExchangeOptions {
            delegate_status: Some(" running ".to_owned()),
            ..Default::default()
        };
        assert!(ok.validate().is_ok());

        let empty = ExchangeOptions {
            delegate_status: Some("   ".to_owned()),
            ..Default::default()
        };
        assert!(empty
            .validate()
            .unwrap_err()
            .to_string()
            .contains("--delegate-status cannot be empty"));

        let ctrl = ExchangeOptions {
            delegate_status: Some("run\nning".to_owned()),
            ..Default::default()
        };
        assert!(ctrl
            .validate()
            .unwrap_err()
            .to_string()
            .contains("control characters"));
    }

    #[test]
    fn enforce_byte_budget_retains_leading_active_delegates_first() {
        let delegates = vec![
            sample_delegate("run-old", "running", "2026-06-01T00:01:00Z"),
            sample_delegate("queued-1", "queued", "2026-06-01T00:02:00Z"),
            sample_delegate("done-new", "completed", "2026-06-01T00:09:00Z"),
            sample_delegate("done-mid", "completed", "2026-06-01T00:08:00Z"),
            sample_delegate("done-old", "completed", "2026-06-01T00:07:00Z"),
        ];
        // Size the budget so envelope + 2 delegates fits, but 3 delegates does not.
        let mut two = sample_view(delegates.clone(), MAX_MAX_BYTES);
        two.delegates = Some(delegates[..2].to_vec());
        two.truncation.delegates_omitted_by_byte_budget = 3;
        two.truncation.max_bytes_capped = true;
        finalize_truncation(&mut two);
        let two_bytes = serde_json::to_vec(&two).unwrap().len();

        let mut three = sample_view(delegates.clone(), MAX_MAX_BYTES);
        three.delegates = Some(delegates[..3].to_vec());
        three.truncation.delegates_omitted_by_byte_budget = 2;
        three.truncation.max_bytes_capped = true;
        finalize_truncation(&mut three);
        let three_bytes = serde_json::to_vec(&three).unwrap().len();
        assert!(two_bytes < three_bytes);

        let budget = two_bytes + 8;
        assert!(budget < three_bytes);

        let mut view = sample_view(delegates, budget);
        view.window.max_bytes = MAX_MAX_BYTES;
        enforce_byte_budget(&mut view, budget, false).unwrap();
        finalize_truncation(&mut view);

        let kept: Vec<&str> = view
            .delegates
            .as_deref()
            .unwrap()
            .iter()
            .map(|d| d.subagent_id.as_str())
            .collect();
        assert_eq!(kept, vec!["run-old", "queued-1"]);
        assert_eq!(view.truncation.delegates_omitted_by_byte_budget, 3);
        assert!(view.truncation.max_bytes_capped);
        assert!(serde_json::to_vec(&view).unwrap().len() <= budget);
    }

    #[test]
    fn default_exchange_options_does_not_cap_max_delegates() {
        let options = ExchangeOptions::default();
        assert_eq!(options.max_delegates, None);
        assert!(options.validate().is_ok());
    }

    #[test]
    fn enforce_byte_budget_reserves_floor_for_active_delegates_against_verbose_exchanges() {
        let delegates = vec![
            sample_delegate("run-active", "running", "2026-06-01T00:05:00Z"),
            sample_delegate("done-old", "completed", "2026-06-01T00:01:00Z"),
        ];
        let budget = 8 * 1024;
        let mut view = sample_view(delegates, budget);
        view.exchanges.push(ExchangePair {
            prompt: ExchangeMessage {
                message_id: "m-prompt".to_owned(),
                role: "user".to_owned(),
                classification: Some("operator".to_owned()),
                created_at: "2026-06-01T00:00:00Z".to_owned(),
                created_by: Some("user".to_owned()),
                creation_source: Some("web".to_owned()),
                input_intent: None,
                sender_thread_id: None,
                scheduled_task_id: None,
                delegated_completion: None,
                notification: None,
                provider_thread_id: None,
                provider_turn_id: None,
                native_item_ref: None,
                text: "p".repeat(6_000),
                text_truncated: None,
                text_chars: None,
            },
            assistant: Some(ExchangeMessage {
                message_id: "m-assistant".to_owned(),
                role: "assistant".to_owned(),
                classification: None,
                created_at: "2026-06-01T00:00:10Z".to_owned(),
                created_by: None,
                creation_source: None,
                input_intent: None,
                sender_thread_id: None,
                scheduled_task_id: None,
                delegated_completion: None,
                notification: None,
                provider_thread_id: None,
                provider_turn_id: None,
                native_item_ref: None,
                text: "a".repeat(6_000),
                text_truncated: None,
                text_chars: None,
            }),
            intervening_by_origin: BTreeMap::new(),
            later_assistant: None,
        });
        view.window.prompts_requested = 1;
        view.window.prompts_returned = 1;
        view.window.operator_prompts_in_range = 1;

        enforce_byte_budget(&mut view, budget, false).unwrap();
        finalize_truncation(&mut view);

        let kept: Vec<&str> = view
            .delegates
            .as_deref()
            .unwrap()
            .iter()
            .map(|d| d.subagent_id.as_str())
            .collect();
        assert!(
            kept.contains(&"run-active"),
            "verbose exchange must not starve active running delegate: {kept:?}"
        );
        assert!(serde_json::to_vec(&view).unwrap().len() <= budget);
    }
}
