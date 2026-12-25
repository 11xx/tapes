use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use super::delegates::REQUIRED_SUBAGENTS_SCHEMA;
use super::{
    ExchangeCounts, ExchangeMessage, ExchangeNativeSession, ExchangePair, ExchangeThread,
    NativeItemRef, OperatorIndexEntry, OPERATOR_INDEX_ROWS, OPERATOR_INDEX_SNIPPET_CHARS,
};
use crate::model::T3Thread;
use crate::t3::{harness_of, native_session_id, sql_literal, T3Store};

pub(super) const MAX_EXCHANGE_SQLITE_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_PROVIDER_THREADS: usize = 64;
const SNIPPET_SQL_FETCH_CHARS: usize = 320;
/// Cap on `delegatedCompletion` and `notification` payloads fetched from SQLite.
const MAX_METADATA_JSON_CHARS: usize = 4_096;

pub(super) const THREADS: &str = "orchestration_v2_projection_threads";
pub(super) const PROVIDER_THREADS: &str = "orchestration_v2_projection_provider_threads";
const MESSAGES: &str = "orchestration_v2_projection_messages";
pub(super) const TURN_ITEMS: &str = "orchestration_v2_projection_turn_items";
pub(super) const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
pub(super) const HANDOFFS: &str = "orchestration_v2_projection_context_handoffs";
pub(super) const RUNS: &str = "orchestration_v2_projection_runs";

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

pub(super) const OPTIONAL_RUNS_COLS: &[&str] = &["run_id", "thread_id", "provider_thread_id"];

#[derive(Clone, Debug)]
pub(super) enum BoundAnchor {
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
pub(super) struct TurnItemMeta {
    ordinal: i64,
    provider_thread_id: Option<String>,
    provider_turn_id: Option<String>,
    pub(super) input_intent: Option<String>,
    native_item_ref: Option<NativeItemRef>,
}

pub(super) fn probe_schema(store: &T3Store, include_delegates: bool) -> Result<(bool, bool)> {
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

pub(super) fn has_columns(
    present: &HashMap<String, BTreeSet<String>>,
    table: &str,
    cols: &[&str],
) -> bool {
    present
        .get(table)
        .is_some_and(|set| cols.iter().all(|col| set.contains(*col)))
}

pub(super) fn probe_tables(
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

pub(super) fn resolve_bound(
    store: &T3Store,
    thread_id: &str,
    flag: &str,
    raw: &str,
) -> Result<BoundAnchor> {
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

pub(super) fn bound_after(from: &BoundAnchor, to: &BoundAnchor) -> bool {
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

pub(super) fn build_exchange_query(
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
pub(super) fn fetch_turn_items(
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

pub(super) fn apply_turn_item_meta(
    msg: &mut ExchangeMessage,
    meta: &TurnItemMeta,
    include_intent: bool,
) {
    if include_intent {
        msg.input_intent.clone_from(&meta.input_intent);
    }
    msg.provider_thread_id.clone_from(&meta.provider_thread_id);
    msg.provider_turn_id.clone_from(&meta.provider_turn_id);
    msg.native_item_ref.clone_from(&meta.native_item_ref);
}

pub(super) fn parse_thread(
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

pub(super) fn parse_native_sessions(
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

pub(super) fn parse_counts(counts_val: &Value, origins_val: Option<Value>) -> ExchangeCounts {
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

pub(super) fn parse_index_rows(index_val: Option<&Value>) -> Vec<OperatorIndexEntry> {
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

pub(super) fn parse_exchange_pairs(
    pairs_val: Option<&Value>,
    turn_chars: usize,
) -> Vec<ExchangePair> {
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

pub(super) fn parse_embedded_array(val: &Value) -> Option<Value> {
    match val {
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_array),
        Value::Array(_) => Some(val.clone()),
        _ => None,
    }
}

pub(super) fn embedded(row: &Value, column: &str) -> Result<Option<Value>> {
    match &row[column] {
        Value::Null => Ok(None),
        Value::String(cell) => serde_json::from_str(cell)
            .with_context(|| format!("the T3 store returned an invalid {column} column"))
            .map(Some),
        other => Ok(Some(other.clone())),
    }
}

pub(super) fn non_empty_str(val: &Value) -> Option<String> {
    val.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}
