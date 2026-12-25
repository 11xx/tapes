use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::query::{embedded, HANDOFFS, MAX_EXCHANGE_SQLITE_BYTES, RUNS, TURN_ITEMS};
use super::OperatorIndexEntry;
use crate::t3::{sql_literal, T3Store};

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

/// Join the latest target run to its marker, never a nearby turn or a
/// similarly named model. Only aggregate counts and exact prompt identities
/// cross the SQLite boundary. The history and summary stay in the host.
pub(super) fn read_handoff(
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
