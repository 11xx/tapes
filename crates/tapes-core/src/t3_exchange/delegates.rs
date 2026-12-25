use std::collections::BTreeMap;

use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::query::{
    embedded, has_columns, non_empty_str, parse_embedded_array, parse_native_sessions,
    probe_tables, MAX_EXCHANGE_SQLITE_BYTES, MAX_PROVIDER_THREADS, OPTIONAL_RUNS_COLS,
    PROVIDER_THREADS, RUNS, SUBAGENTS, THREADS,
};
use super::{ExchangeNativeSession, EXCHANGE_BASIS};
use crate::model::T3Thread;
use crate::t3::{sql_literal, T3Store};

pub(super) const MAX_DELEGATE_ROWS: usize = 4096;
/// Lower bound on the serialized JSON size of one `ExchangeDelegate` (including comma).
/// Used to bound the SQL `LIMIT` safely without changing byte-budget results.
pub(super) const MIN_DELEGATE_JSON_BYTES: usize = 80;

pub(super) const REQUIRED_SUBAGENTS_SCHEMA: &[(&str, &[&str])] = &[(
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

pub(super) fn fetch_thread_delegates(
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
