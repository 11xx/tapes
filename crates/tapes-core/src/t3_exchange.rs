//! Read-only T3 Code host exchange view (`tapes-exchange/1`).
//!
//! T3 Code's `statev2.sqlite` holds a mutable host projection of thread
//! messages and turn items. This view reads that projection strictly read-only
//! via single-thread indexed queries and keeps it separate from native
//! transcripts: it never annotates or mutates native `Turn.origin`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{anyhow, bail, ensure, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::t3::{sql_literal, T3Store};

mod budget;
mod delegates;
mod handoff;
mod query;

pub use budget::ExchangeTruncation;
pub use delegates::{
    read_thread_delegates, summarize_thread_delegates, DelegateSummary, ExchangeDelegate,
    ThreadDelegates,
};
pub use handoff::ProviderHandoff;

use budget::{enforce_byte_budget, finalize_truncation};
use delegates::{fetch_thread_delegates, MAX_DELEGATE_ROWS, MIN_DELEGATE_JSON_BYTES};
use handoff::read_handoff;
use query::{
    apply_turn_item_meta, bound_after, build_exchange_query, embedded, fetch_turn_items,
    parse_counts, parse_exchange_pairs, parse_index_rows, parse_thread, probe_schema,
    resolve_bound, MAX_EXCHANGE_SQLITE_BYTES,
};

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
