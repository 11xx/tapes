use std::collections::HashSet;

use serde_json::Value;

use super::lineage::payload_json;
use crate::backend::{timestamp, UnmappedTally};
use crate::content::{parts_from_array, project_text, tool_coverage, tool_part};
use crate::event::{Bounded, EventKind, ToolEvent};
use crate::model::{is_known_envelope, is_known_notice, Role, Turn, TurnKind};

/// Codex writes no field naming who a user message came from; the elements it
/// wraps its own text in are what separate that text from somebody's request.
/// A message whose every block is context the harness attached is ambient,
/// one that adds only a message the harness raised on its own is a notice, and
/// any other text was addressed to the agent. Each message answers from its
/// own record, so every read of it gives the same kind.
pub(crate) fn codex_user_kind(payload: &Value) -> TurnKind {
    let blocks = payload["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "input_text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>();
    if blocks.is_empty() {
        TurnKind::Operator
    } else if blocks.iter().all(|block| is_known_envelope(block)) {
        TurnKind::Ambient
    } else if blocks
        .iter()
        .all(|block| is_known_envelope(block) || is_known_notice(block))
    {
        TurnKind::Notice
    } else {
        TurnKind::Operator
    }
}

/// Codex records much of its tool work twice: a `response_item` the model
/// saw, and an `event_msg` item the runtime reports. Code mode records the
/// operations its `exec` script ran only as items, so an item is a tool turn
/// of its own unless a record read before it names the same operation.
/// Reading a recording's records in order through one `CodexTurns` keeps
/// each operation once.
#[derive(Default)]
pub(super) struct CodexTurns {
    /// Every `id` and `call_id` a `response_item` has carried so far.
    response_ids: HashSet<String>,
    /// Runtime item ids whose `item_started` record was reached in this read.
    /// A completed item outside this set carries both halves of its own
    /// operation, because its one record contains the invocation and result.
    started_runtime_ids: HashSet<String>,
    /// The ids and actions of web searches turned into a turn whose other
    /// record has not been read yet, and whether that turn came from the item.
    /// Codex records a search both as an item and as a `web_search_call`, in
    /// either order; a record of the other kind sharing a key consumes the
    /// pending one, so a search repeated later is a turn of its own.
    searches: Vec<(bool, Vec<String>)>,
    /// The records that produced no turn.
    unmapped: UnmappedTally,
}

impl CodexTurns {
    /// The record's turns, counted as built.
    pub(super) fn counted(&mut self, value: &Value) -> Vec<Turn> {
        let turns = self.parse(value);
        crate::counters::built_turns(turns.len());
        turns
    }

    pub(super) fn parse(&mut self, value: &Value) -> Vec<Turn> {
        let turns = self.parse_unless_mirrored(value);
        if let Some(turns) = &turns {
            if turns.is_empty() {
                let (native_type, declined) = codex_unmapped(value);
                self.unmapped.add(native_type, declined);
            }
        } else {
            self.unmapped.add(codex_unmapped(value).0, true);
        }
        turns.unwrap_or_default()
    }

    /// The records a read represented as no turn, mirrors among them.
    pub(super) fn unmapped(self) -> crate::model::UnmappedRecords {
        self.unmapped.finish()
    }

    /// The record's turns, or nothing when it mirrors a record already read.
    fn parse_unless_mirrored(&mut self, value: &Value) -> Option<Vec<Turn>> {
        let payload = &value["payload"];
        let mut completed_only = false;
        match value["type"].as_str() {
            Some("response_item") => {
                for key in ["id", "call_id"] {
                    if let Some(id) = payload[key].as_str() {
                        self.response_ids.insert(id.to_owned());
                    }
                }
                if payload["type"] == "web_search_call" && !self.first_search(payload, false) {
                    return None;
                }
            }
            Some("event_msg") => {
                let item = &payload["item"];
                if payload["type"] == "item_started" && is_codex_runtime_tool(item) {
                    if let Some(id) = item["id"].as_str() {
                        self.started_runtime_ids.insert(id.to_owned());
                    }
                } else if payload["type"] == "item_completed" && is_codex_runtime_tool(item) {
                    completed_only = item["id"]
                        .as_str()
                        .is_some_and(|id| !self.started_runtime_ids.contains(id));
                }
                if item["type"] == "WebSearch" {
                    if !self.first_search(item, true) {
                        return None;
                    }
                } else if item["id"]
                    .as_str()
                    .is_some_and(|id| self.response_ids.contains(id))
                {
                    return None;
                }
            }
            _ => {}
        }
        Some(parse_turns(value, completed_only))
    }

    /// Whether this is the first record of its web search: remembered when
    /// it is, and consuming the first record's keys when it is the second.
    fn first_search(&mut self, search: &Value, item: bool) -> bool {
        let keys = [
            search["id"].as_str().map(str::to_owned),
            (!search["action"].is_null()).then(|| search["action"].to_string()),
        ];
        let keys = keys.into_iter().flatten().collect::<Vec<_>>();
        match self.searches.iter().position(|(pending_item, pending)| {
            *pending_item != item && pending.iter().any(|key| keys.contains(key))
        }) {
            Some(first) => {
                self.searches.remove(first);
                false
            }
            None => {
                self.searches.push((item, keys));
                true
            }
        }
    }
}

/// The native type a Codex record that produced no turn is counted under —
/// `type`, then `payload.type`, then an item's `type` — and whether the reader
/// declines it: the session header and settings it reads, accounting and
/// lifecycle events, and the items that restate a message, reasoning, or
/// compaction the reader already represents.
fn codex_unmapped(value: &Value) -> (String, bool) {
    let payload = &value["payload"];
    let native_type = [
        value["type"].as_str(),
        payload["type"].as_str(),
        payload["item"]["type"].as_str(),
    ]
    .into_iter()
    .map_while(|part| part)
    .collect::<Vec<_>>()
    .join("/");
    let declined = matches!(
        native_type.as_str(),
        "session_meta"
            | "turn_context"
            | "token_usage_record"
            | "event_msg/token_count"
            | "event_msg/task_started"
            | "event_msg/task_complete"
            | "event_msg/turn_aborted"
            | "event_msg/thread_settings_applied"
            | "event_msg/item_completed/Reasoning"
            | "event_msg/item_completed/AgentMessage"
            | "event_msg/item_completed/UserMessage"
            | "event_msg/item_completed/ContextCompaction"
            | "event_msg/item_completed/Plan"
    );
    (native_type, declined)
}

pub(crate) fn parse_turns(value: &Value, completed_only: bool) -> Vec<Turn> {
    if value["type"] == "event_msg"
        && matches!(
            value["payload"]["type"].as_str(),
            Some("item_started" | "item_completed")
        )
    {
        let payload = &value["payload"];
        let item = &payload["item"];
        if !is_codex_runtime_tool(item) {
            return Vec::new();
        }
        let completed = payload["type"] == "item_completed";
        let event = codex_runtime_tool_event(item, completed, completed_only);
        return vec![Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role: Role::Tool,
            kind: TurnKind::Tool,
            text: item.to_string(),
            ts: timestamp(&value["timestamp"]),
            ordinal: 0,
            native_id: item["id"]
                .as_str()
                .or_else(|| payload["id"].as_str())
                .map(str::to_owned),
            request_turn_id: payload["turn_id"].as_str().map(str::to_owned),
            metadata: None,
            record_ref: None,
            channel: None,
            recipient: None,
            parts: vec![tool_part(item, "payload.item", "codex-item")],
            coverage: Some(tool_coverage()),
            tool: Some(event),
        }];
    }
    if value["type"] != "response_item" {
        return Vec::new();
    }
    let payload = &value["payload"];
    let ts = timestamp(&value["timestamp"]);
    let native_id = payload["id"].as_str().map(str::to_owned);
    let (role, kind, text, tool, parts, coverage) = match payload["type"].as_str() {
        Some("message") => {
            let role = match payload["role"].as_str() {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                Some("system") => Role::System,
                Some("developer") => Role::Developer,
                _ => return Vec::new(),
            };
            let (parts, coverage) = parts_from_array(&payload["content"], "payload.content");
            let text = project_text(&parts);
            let kind = role.kind().unwrap_or_else(|| codex_user_kind(payload));
            (role, kind, text, None, parts, coverage)
        }
        Some("reasoning") => {
            let text = reasoning_text(payload);
            let parts = if text == "[encrypted reasoning]" {
                vec![crate::content::ContentPart::Unknown {
                    native_kind: "encrypted".to_owned(),
                    descriptor: crate::content::bounded_shape(payload),
                    source_field: "payload.encrypted_content".to_owned(),
                    record_ref: None,
                }]
            } else {
                vec![crate::content::text_part(
                    text.as_str(),
                    "payload.summary",
                    "reasoning",
                )]
            };
            let coverage = if text == "[encrypted reasoning]" {
                crate::content::ContentCoverage {
                    carrier: crate::content::ContentCarrier::DirectPart,
                    availability: crate::content::ContentAvailability::Unknown,
                    retained_parts: 1,
                    omitted_parts: 0,
                    omitted_reason: Some("encrypted-reasoning-placeholder".to_owned()),
                }
            } else {
                crate::content::ContentCoverage {
                    carrier: crate::content::ContentCarrier::DirectPart,
                    availability: crate::content::ContentAvailability::RetainedBody,
                    retained_parts: 1,
                    omitted_parts: 0,
                    omitted_reason: None,
                }
            };
            (
                Role::Reasoning,
                TurnKind::Reasoning,
                text,
                None,
                parts,
                coverage,
            )
        }
        Some("web_search_call") => (
            Role::Tool,
            TurnKind::Tool,
            payload.to_string(),
            Some(codex_runtime_tool_event(payload, true, false)),
            vec![tool_part(payload, "payload", "web_search_call")],
            tool_coverage(),
        ),
        Some(
            subtype @ ("function_call"
            | "function_call_output"
            | "custom_tool_call"
            | "custom_tool_call_output"),
        ) => (
            Role::Tool,
            TurnKind::Tool,
            payload.to_string(),
            Some(codex_tool_event(payload, subtype)),
            vec![tool_part(payload, "payload", subtype)],
            tool_coverage(),
        ),
        _ => return Vec::new(),
    };
    ((!text.is_empty()) || !parts.is_empty())
        .then_some(Turn {
            origin: None,
            text_truncated: None,
            text_chars: None,
            context_event: None,
            model: None,
            role,
            kind,
            text,
            ts,
            ordinal: 0,
            native_id,
            request_turn_id: payload["turn_id"]
                .as_str()
                .or_else(|| payload["context"]["turn_id"].as_str())
                .map(str::to_owned),
            metadata: None,
            record_ref: None,
            channel: payload["channel"].as_str().map(str::to_owned),
            recipient: payload["recipient"].as_str().map(str::to_owned),
            parts,
            coverage: Some(coverage),
            tool,
        })
        .into_iter()
        .collect()
}

fn is_codex_runtime_tool(item: &Value) -> bool {
    // The native item variants that describe a tool operation. AgentMessage,
    // Reasoning, UserMessage, ContextCompaction, and Plan (the text of the
    // `<proposed_plan>` assistant message that follows it) mirror
    // conversation state; a tool item that mirrors a `response_item` is left
    // out by `CodexTurns`.
    matches!(
        item["type"].as_str(),
        Some(
            "CommandExecution"
                | "FileChange"
                | "McpToolCall"
                | "ImageView"
                | "Extension"
                | "WebSearch"
                | "CollabAgentToolCall"
                | "SubAgentActivity"
        )
    )
}

fn codex_tool_event(payload: &Value, subtype: &str) -> ToolEvent {
    let call = matches!(subtype, "function_call" | "custom_tool_call");
    let arguments = match subtype {
        "function_call" => Bounded::retaining_value(&payload["arguments"]),
        "custom_tool_call" => Bounded::retaining_value(&payload["input"]),
        _ => None,
    };
    let argument_value = match subtype {
        "function_call" => payload_json(&payload["arguments"]),
        "custom_tool_call" => payload_json(&payload["input"]),
        _ => Value::Null,
    };
    ToolEvent {
        kind: if call {
            EventKind::ToolCall
        } else {
            EventKind::ToolResult
        },
        subtype: subtype.to_owned(),
        name: call
            .then(|| payload["name"].as_str())
            .flatten()
            .map(str::to_owned),
        call_id: payload["call_id"].as_str().map(str::to_owned),
        status: (subtype == "custom_tool_call")
            .then(|| payload["status"].as_str())
            .flatten()
            .map(str::to_owned),
        arguments,
        output: (!call)
            .then(|| Bounded::from_value(&payload["output"]))
            .flatten(),
        read: call
            .then(|| {
                matches!(
                    payload["name"].as_str(),
                    Some("exec_command" | "shell_command")
                )
                .then(|| {
                    argument_value["cmd"]
                        .as_str()
                        .and_then(crate::event::shell_read)
                })
                .flatten()
            })
            .flatten(),
        returned_read: (!call).then(|| codex_returned_read(&payload["output"])),
        commit_scan: (!call)
            .then(|| codex_commit_scan(&payload["output"]))
            .flatten(),
        edit_scan: (!call).then(|| {
            // Only the head of a result states how it ended.
            let output = &payload["output"];
            let head = output
                .as_str()
                .or_else(|| output[0]["text"].as_str())
                .unwrap_or_default();
            crate::edit_observations::EditScan::codex_text(head)
        }),
        completed_ts: None,
        invocations: if call {
            crate::event::invocations_from_tool(
                payload["name"].as_str(),
                match subtype {
                    "function_call" => &payload["arguments"],
                    "custom_tool_call" => &payload["input"],
                    _ => &argument_value,
                },
                "payload.arguments",
            )
        } else {
            Vec::new()
        },
        artifact_references: if call {
            crate::event::artifact_references(&argument_value)
        } else {
            crate::event::artifact_references(&payload_json(&payload["output"]))
        },
        artifact_consumptions: Vec::new(),
        exit: None,
        self_contained: false,
    }
}

/// The commit lines of a shell result, and how its process ended. Codex nests
/// each command's result as a JSON object inside the text part, with its
/// `exit_code`; a result may also state an exit code on a line of its own, and
/// a script that threw as `Script failed`.
fn codex_commit_scan(output: &Value) -> Option<crate::commit_observations::ResultScan> {
    use crate::commit_observations::{decoded_result, Outcome, ResultScan};
    let (text, recorded) = decoded_result(output)?;
    let stated = text.lines().take(8).find_map(|line| {
        line.strip_prefix("Process exited with code ")
            .or_else(|| line.strip_prefix("Exit code: "))
            .and_then(|code| code.trim().parse::<i64>().ok())
            .map(|code| Outcome::from_exit(Some(code)))
            .or_else(|| (line == "Script failed").then_some(Outcome::Failed))
    });
    let outcome = match (recorded, stated) {
        (Outcome::Failed, _) | (_, Some(Outcome::Failed)) => Outcome::Failed,
        (Outcome::Succeeded, _) | (_, Some(Outcome::Succeeded)) => Outcome::Succeeded,
        _ => Outcome::Unknown,
    };
    Some(ResultScan::of(&text, outcome))
}

fn codex_returned_read(output: &Value) -> crate::event::ReturnedRead {
    let Some(text) = output.as_str() else {
        return crate::event::returned_read(output, None);
    };
    let status = text
        .lines()
        .find_map(|line| line.strip_prefix("Process exited with code "))
        .and_then(|code| code.parse::<i64>().ok())
        .map(|code| code == 0);
    let bytes = text
        .split_once("\nOutput:\n")
        .or_else(|| text.split_once("\nFinal output:\n"))
        .map(|(_, body)| body)
        .or_else(|| (!text.starts_with("Chunk ID:")).then_some(text));
    bytes.map_or(
        crate::event::ReturnedRead {
            succeeded: status,
            sha256: None,
            content_sha256: None,
            content_lines: None,
        },
        |bytes| crate::event::returned_read(&Value::String(bytes.to_owned()), status),
    )
}

fn codex_runtime_tool_event(item: &Value, completed: bool, completed_only: bool) -> ToolEvent {
    let arguments = runtime_arguments(item);
    ToolEvent {
        kind: if completed && !completed_only {
            EventKind::ToolResult
        } else {
            EventKind::ToolCall
        },
        subtype: item["type"].as_str().unwrap_or("codex-item").to_owned(),
        name: item["type"].as_str().map(str::to_owned),
        call_id: item["id"].as_str().map(str::to_owned),
        status: item["status"].as_str().map(str::to_owned),
        arguments: (completed_only || !completed)
            .then(|| arguments.and_then(|value| Bounded::retaining_value(&value)))
            .flatten(),
        output: completed
            .then(|| {
                [
                    "stdout",
                    "stderr",
                    "formatted_output",
                    "aggregated_output",
                    "result",
                    "results",
                    "action",
                ]
                .into_iter()
                .find_map(|key| Bounded::from_value(&item[key]))
            })
            .flatten(),
        read: (completed_only || !completed)
            .then(|| {
                item["command"]
                    .as_str()
                    .or_else(|| item["cmd"].as_str())
                    .and_then(crate::event::shell_read)
            })
            .flatten(),
        returned_read: completed.then(|| {
            crate::event::returned_read(
                &item["stdout"],
                item["exit_code"].as_i64().map(|code| code == 0),
            )
        }),
        edit_scan: completed.then(|| {
            if item["type"] == "FileChange" {
                crate::edit_observations::EditScan::codex_file_change(item)
            } else {
                crate::edit_observations::EditScan::outcome_only(
                    crate::commit_observations::Outcome::from_exit(item["exit_code"].as_i64()),
                )
            }
        }),
        commit_scan: completed
            .then(|| {
                ["aggregated_output", "stdout", "formatted_output"]
                    .into_iter()
                    .find_map(|key| item[key].as_str())
            })
            .flatten()
            .map(|text| {
                crate::commit_observations::ResultScan::of(
                    text,
                    crate::commit_observations::Outcome::from_exit(item["exit_code"].as_i64()),
                )
            }),
        completed_ts: completed
            .then(|| timestamp(&item["completed_at"]))
            .flatten(),
        invocations: crate::event::structured_runtime_invocations(item, "payload.item.command"),
        artifact_references: if completed {
            crate::event::artifact_references(item)
        } else {
            Vec::new()
        },
        artifact_consumptions: Vec::new(),
        exit: (completed && item["type"] == "CommandExecution")
            .then(|| item["exit_code"].as_i64())
            .flatten(),
        self_contained: completed_only,
    }
}

fn runtime_arguments(item: &Value) -> Option<Value> {
    ["command", "arguments", "input", "path", "query", "changes"]
        .into_iter()
        .find_map(|field| item.get(field).filter(|value| !value.is_null()).cloned())
}

fn reasoning_text(payload: &Value) -> String {
    let text = ["summary", "content"]
        .into_iter()
        .flat_map(|field| payload[field].as_array().into_iter().flatten())
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        text
    } else if payload["encrypted_content"].as_str().is_some() {
        "[encrypted reasoning]".to_owned()
    } else {
        String::new()
    }
}
