//! Human-readable T3 Code exchange projection rendering.

use agent_tapes_core::model::{human_bytes, human_timestamp};

pub(crate) fn render_exchange_human(
    view: &agent_tapes_core::t3_exchange::ExchangeView,
    max_bytes: usize,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# T3 exchange ({}, mutable host read model) | thread: {} \"{}\" | read_at: {}",
        view.basis,
        view.thread.thread_id,
        view.thread.title,
        human_timestamp(view.read_at),
    );
    let _ = writeln!(out, "# database: {}", view.database.display());
    let _ = writeln!(out, "# caveat: {}", view.caveat);
    let c = &view.counts;
    let _ = writeln!(
        out,
        "# counts: total={} non_user={} user={} (operator={}, user/server={}, agent={}, unrecorded={}, other={})",
        c.total_messages,
        c.non_user_messages,
        c.user_role_messages,
        c.operator,
        c.user_server,
        c.agent,
        c.unrecorded,
        c.other,
    );
    let w = &view.window;
    let _ = writeln!(
        out,
        "# window: showing {} of {} operator prompt(s) in range (omitted: {} before, {} after; budgets: turn_chars={}, max_bytes={})",
        w.prompts_returned,
        w.operator_prompts_in_range,
        w.omitted_before,
        w.omitted_after,
        w.turn_chars,
        human_bytes(w.max_bytes as u64),
    );
    if !view.thread.native_sessions.is_empty() {
        let providers: Vec<String> = view
            .thread
            .native_sessions
            .iter()
            .map(|s| {
                let driver = s.driver.as_deref().unwrap_or("unknown");
                let native = s.native_id.as_deref().unwrap_or("(pending)");
                let active = if s.active { " [active]" } else { "" };
                format!("{driver}:{native}{active}")
            })
            .collect();
        let _ = writeln!(out, "# providers: {}", providers.join(", "));
    }
    if view.thread.deleted {
        let _ = writeln!(out, "# status: T3 marks this thread deleted");
    }

    if let Some(h) = &view.provider_handoff {
        let _ = writeln!(
            out,
            "# Provider handoff: {} → {} at run {} ({})",
            h.from_model.as_deref().unwrap_or("source unspecified"),
            h.to_model.as_deref().unwrap_or("target unspecified"),
            h.target_run,
            h.strategy
        );
        let _ = writeln!(
            out,
            "# Runs {}–{}: {} selected, {} omitted. Host selection only, delivery unconfirmed.",
            h.first_run, h.last_run, h.selected_items, h.omitted_items
        );
        if h.prompt_coverage.values().any(|status| status == "omitted") {
            let _ = writeln!(out, "# Inspect a missing prompt with tapes exchange <thread> --from <message-id> --prompts 1");
        }
    }

    if !view.operator_index.is_empty() {
        let _ = writeln!(
            out,
            "\nOperator prompt index (last {} of {}):",
            view.operator_index.len(),
            c.operator,
        );
        for entry in &view.operator_index {
            let intent = entry
                .input_intent
                .as_deref()
                .map_or_else(String::new, |i| format!(" [intent={i}]"));
            let coverage = view
                .provider_handoff
                .as_ref()
                .and_then(|h| h.prompt_coverage.get(&entry.message_id))
                .map_or_else(String::new, |status| format!(" [handoff={status}]"));
            let ellipsis = if entry.snippet_truncated == Some(true) {
                "…"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  {}  {}{intent}{coverage}  {}{ellipsis}",
                entry.created_at, entry.message_id, entry.snippet,
            );
        }
    }

    let mut exchanges_buf = String::new();
    if view.exchanges.is_empty() {
        let _ = writeln!(
            exchanges_buf,
            "\n(no classified operator prompts in the selected window)"
        );
    } else {
        let total = view.exchanges.len();
        for (idx, pair) in view.exchanges.iter().enumerate() {
            let _ = writeln!(exchanges_buf, "\n--- Exchange {}/{total} ---", idx + 1);
            render_exchange_message(&mut exchanges_buf, &pair.prompt, "operator");
            if let Some(assistant) = &pair.assistant {
                let _ = writeln!(exchanges_buf);
                render_exchange_message(&mut exchanges_buf, assistant, "assistant");
            } else {
                let _ = writeln!(
                    exchanges_buf,
                    "\n[assistant: none before next user-role message]"
                );
            }
            if !pair.intervening_by_origin.is_empty() {
                let origins = pair
                    .intervening_by_origin
                    .iter()
                    .map(|(k, n)| format!("{k}={n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(exchanges_buf, "\n[Intervening inputs: {origins}]");
                if let Some(later) = &pair.later_assistant {
                    let _ = writeln!(
                        exchanges_buf,
                        "[Later thread activity may concern another task. Completion unconfirmed.]"
                    );
                    render_exchange_message(&mut exchanges_buf, later, "later assistant");
                }
            }
        }
    }

    let mut delegates_buf = String::new();
    if let Some(summary) = &view.delegates_summary {
        render_exchange_delegates(
            &mut delegates_buf,
            summary,
            view.delegates.as_deref(),
            view.window.delegate_status.as_deref(),
        );
    }

    let mut note_buf = String::new();
    if view.truncated {
        let t = &view.truncation;
        let mut parts = Vec::new();
        if t.window_omitted > 0 {
            parts.push(format!(
                "{} operator prompt(s) outside window",
                t.window_omitted
            ));
        }
        if t.turn_chars_truncated > 0 {
            parts.push(format!("{} message(s) text-capped", t.turn_chars_truncated));
        }
        if t.omitted_by_byte_budget > 0 {
            parts.push(format!(
                "{} exchange(s) dropped by --max-bytes",
                t.omitted_by_byte_budget
            ));
        }
        if t.handoff_omitted_by_byte_budget {
            parts.push("provider handoff dropped by --max-bytes".to_owned());
        }
        if t.delegates_omitted_by_byte_budget > 0 {
            parts.push(format!(
                "{} delegate(s) dropped by --max-bytes",
                t.delegates_omitted_by_byte_budget
            ));
        }
        if t.delegates_omitted_by_limit > 0 {
            parts.push(format!(
                "{} delegate(s) omitted by row limit",
                t.delegates_omitted_by_limit
            ));
        }
        if t.max_bytes_capped {
            parts.push(format!(
                "capped to --max-bytes {}",
                human_bytes(w.max_bytes as u64)
            ));
        }
        if t.max_bytes_exceeded {
            parts.push("minimum envelope exceeded --max-bytes".to_owned());
        }
        let _ = writeln!(note_buf, "\nNote: Truncated: {}.", parts.join("; "));
    }

    let total_len = out
        .len()
        .saturating_add(exchanges_buf.len())
        .saturating_add(delegates_buf.len())
        .saturating_add(note_buf.len());
    if total_len <= max_bytes {
        out.push_str(&exchanges_buf);
        out.push_str(&delegates_buf);
        out.push_str(&note_buf);
        return out;
    }

    let marker = format!("\n[output truncated to {max_bytes} bytes]\n");
    let fixed_with_delegates = out
        .len()
        .saturating_add(marker.len())
        .saturating_add(delegates_buf.len())
        .saturating_add(note_buf.len());
    if fixed_with_delegates <= max_bytes {
        let body_budget = max_bytes - fixed_with_delegates;
        out.push_str(truncate_utf8(&exchanges_buf, body_budget));
        out.push_str(&marker);
        out.push_str(&delegates_buf);
        out.push_str(&note_buf);
        return out;
    }

    let fixed_with_note = out
        .len()
        .saturating_add(marker.len())
        .saturating_add(note_buf.len());
    if fixed_with_note <= max_bytes {
        let delegates_budget = max_bytes - fixed_with_note;
        out.push_str(&marker);
        out.push_str(truncate_utf8(&delegates_buf, delegates_budget));
        out.push_str(&note_buf);
        return out;
    }

    let marker_and_note = marker.len().saturating_add(note_buf.len());
    if marker_and_note <= max_bytes {
        let header_budget = max_bytes - marker_and_note;
        let mut trimmed = truncate_utf8(&out, header_budget).to_owned();
        trimmed.push_str(&marker);
        trimmed.push_str(&note_buf);
        return trimmed;
    }

    out.push_str(&exchanges_buf);
    out.push_str(&delegates_buf);
    out.push_str(&note_buf);
    let keep = max_bytes.saturating_sub(marker.len());
    let mut trimmed = truncate_utf8(&out, keep).to_owned();
    let remaining = max_bytes.saturating_sub(trimmed.len());
    trimmed.push_str(truncate_utf8(&marker, remaining));
    trimmed
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    let mut boundary = max_bytes.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &text[..boundary]
}

fn render_exchange_message(
    out: &mut String,
    msg: &agent_tapes_core::t3_exchange::ExchangeMessage,
    label: &str,
) {
    use std::fmt::Write as _;

    let mut meta = vec![msg.created_at.clone(), format!("id={}", msg.message_id)];
    match (msg.created_by.as_deref(), msg.creation_source.as_deref()) {
        (Some(by), Some(src)) => meta.push(format!("by={by}/{src}")),
        (Some(by), None) => meta.push(format!("by={by}")),
        (None, Some(src)) => meta.push(format!("by=unrecorded/{src}")),
        (None, None) => {}
    }
    if let Some(intent) = &msg.input_intent {
        meta.push(format!("intent={intent}"));
    }
    if let Some(native) = &msg.native_item_ref {
        let driver = native.driver.as_deref().unwrap_or("unknown");
        let nid = native.native_id.as_deref().unwrap_or("?");
        match native.strength.as_deref() {
            Some(strength) => meta.push(format!("native={driver}:{nid}({strength})")),
            None => meta.push(format!("native={driver}:{nid}")),
        }
    }
    let _ = writeln!(out, "[{label} {}]", meta.join(" "));
    let _ = writeln!(out, "{}", msg.text);
    if msg.text_truncated == Some(true) {
        if let Some(original) = msg.text_chars {
            let omitted = original.saturating_sub(msg.text.chars().count());
            let _ = writeln!(out, "[{omitted} characters omitted]");
        }
    }
}

fn render_exchange_delegates(
    out: &mut String,
    summary: &agent_tapes_core::t3_exchange::DelegateSummary,
    delegates: Option<&[agent_tapes_core::t3_exchange::ExchangeDelegate]>,
    status_filter: Option<&str>,
) {
    use std::fmt::Write as _;

    let _ = writeln!(
        out,
        "\nHost delegates (basis: {}, mutable host state, not native stop-evidence):",
        agent_tapes_core::t3_exchange::EXCHANGE_BASIS,
    );
    let mut origins = format!(
        "app_owned={}, provider_native={}",
        summary.app_owned, summary.provider_native
    );
    if summary.other_origin > 0 {
        let _ = write!(origins, ", other={}", summary.other_origin);
    }
    if summary.by_status.is_empty() {
        let _ = writeln!(out, "  summary: total={} ({origins})", summary.total);
    } else {
        let statuses: Vec<String> = summary
            .by_status
            .iter()
            .map(|(status, count)| format!("{status}={count}"))
            .collect();
        let _ = writeln!(
            out,
            "  summary: total={} ({origins}) | status: {}",
            summary.total,
            statuses.join(", "),
        );
    }
    let Some(rows) = delegates else {
        return;
    };
    let matching_total = match status_filter {
        Some(status) => summary.by_status.get(status).copied().unwrap_or(0),
        None => summary.total,
    };
    if rows.is_empty() {
        match status_filter {
            Some(status) if matching_total == 0 => {
                let _ = writeln!(
                    out,
                    "  (no host delegates with status `{status}` recorded for this thread)"
                );
            }
            Some(status) => {
                let _ = writeln!(
                    out,
                    "  (0 of {matching_total} `{status}` delegate rows shown within byte budget)"
                );
            }
            None if summary.total == 0 => {
                let _ = writeln!(out, "  (no host delegates recorded for this thread)");
            }
            None => {
                let _ = writeln!(
                    out,
                    "  (0 of {} delegate rows shown within byte budget)",
                    summary.total
                );
            }
        }
        return;
    }
    match status_filter {
        Some(status) if rows.len() < matching_total => {
            let _ = writeln!(
                out,
                "  filter: status={status} — showing newest {} of {matching_total} matching delegate(s) (of {} total):",
                rows.len(),
                summary.total
            );
        }
        Some(status) => {
            let _ = writeln!(
                out,
                "  filter: status={status} ({} matching of {} total, newest first):",
                rows.len(),
                summary.total
            );
        }
        None if rows.len() < summary.total => {
            let _ = writeln!(
                out,
                "  showing {} of {} delegate(s) (active first, newest first):",
                rows.len(),
                summary.total
            );
        }
        None => {}
    }
    for d in rows {
        let ts = d.started_at.as_deref().unwrap_or(&d.updated_at);
        let origin = if d.native_lineage {
            format!("{} [native_lineage]", d.origin)
        } else {
            d.origin.clone()
        };
        let provider = match (d.driver.as_deref(), d.provider_instance_id.as_deref()) {
            (Some(drv), Some(inst)) if inst != drv => format!("{drv}({inst})"),
            (Some(drv), _) => drv.to_owned(),
            (None, Some(inst)) => inst.to_owned(),
            (None, None) => "-".to_owned(),
        };
        let target = match (&d.child_link, &d.child_thread_id) {
            (Some(link), _) => link.clone(),
            (None, Some(cid)) => format!("{cid} [unresolved]"),
            (None, None) => format!("{} [no-child-thread]", d.subagent_id),
        };
        let mut extras = Vec::new();
        if let Some(title) = d.child_title.as_deref() {
            extras.push(format!("\"{title}\""));
        }
        if d.child_deleted == Some(true) {
            extras.push("[deleted]".to_owned());
        }
        if let Some(first) = d.child_native_sessions.first() {
            let h = first
                .harness
                .as_deref()
                .or(first.driver.as_deref())
                .unwrap_or("unknown");
            let nid = first.native_id.as_deref().unwrap_or("(pending)");
            let more = if d.child_native_sessions.len() > 1 {
                format!(" +{}", d.child_native_sessions.len() - 1)
            } else {
                String::new()
            };
            extras.push(format!("[native={h}:{nid}{more}]"));
        }
        if let Some(delivery) = d.completion_delivery_state.as_deref() {
            extras.push(format!("[delivery={delivery}]"));
        }
        if extras.is_empty() {
            let _ = writeln!(out, "  {ts}  {}  {origin}  {provider}  {target}", d.status);
        } else {
            let _ = writeln!(
                out,
                "  {ts}  {}  {origin}  {provider}  {target}  {}",
                d.status,
                extras.join(" "),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::path::PathBuf;

    #[test]
    fn render_exchange_human_preserves_delegates_and_truncation_note_under_max_bytes() {
        use agent_tapes_core::t3_exchange::{
            DelegateSummary, ExchangeCounts, ExchangeDelegate, ExchangeMessage, ExchangePair,
            ExchangeThread, ExchangeTruncation, ExchangeView, ExchangeWindow, EXCHANGE_BASIS,
            EXCHANGE_SCHEMA,
        };
        use std::collections::BTreeMap;

        let mut by_status = BTreeMap::new();
        by_status.insert("running".to_owned(), 1);
        let view = ExchangeView {
            schema: EXCHANGE_SCHEMA.to_owned(),
            basis: EXCHANGE_BASIS.to_owned(),
            read_at: Utc::now(),
            database: PathBuf::from("/tmp/statev2.sqlite"),
            caveat: "mutable host projection".to_owned(),
            native_command: None,
            thread: ExchangeThread {
                thread_id: "thread-1".to_owned(),
                environment_id: None,
                link: "t3-thread://v2/env/thread-1".to_owned(),
                title: "budget test".to_owned(),
                default_provider: None,
                active_provider_thread_id: None,
                deleted: false,
                native_sessions: Vec::new(),
            },
            counts: ExchangeCounts {
                total_messages: 2,
                non_user_messages: 1,
                user_role_messages: 1,
                operator: 1,
                ..Default::default()
            },
            window: ExchangeWindow {
                prompts_requested: 1,
                prompts_returned: 1,
                operator_prompts_in_range: 3,
                omitted_before: 2,
                omitted_after: 0,
                from: None,
                to: None,
                delegate_status: None,
                turn_chars: 4000,
                max_bytes: 1800,
            },
            truncated: true,
            truncation: ExchangeTruncation {
                window_omitted: 2,
                ..Default::default()
            },
            operator_index: Vec::new(),
            provider_handoff: None,
            exchanges: vec![ExchangePair {
                prompt: ExchangeMessage {
                    message_id: "m1".to_owned(),
                    role: "user".to_owned(),
                    classification: Some("operator".to_owned()),
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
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
                    text: "a".repeat(3000),
                    text_truncated: None,
                    text_chars: None,
                },
                assistant: Some(ExchangeMessage {
                    message_id: "m2".to_owned(),
                    role: "assistant".to_owned(),
                    classification: None,
                    created_at: "2026-01-01T00:00:05Z".to_owned(),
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
                    text: "b".repeat(3000),
                    text_truncated: None,
                    text_chars: None,
                }),
                intervening_by_origin: BTreeMap::new(),
                later_assistant: None,
            }],
            delegates_summary: Some(DelegateSummary {
                total: 1,
                by_status,
                app_owned: 1,
                provider_native: 0,
                other_origin: 0,
                drill_down_command: "tapes exchange --delegates thread-1".to_owned(),
            }),
            delegates: Some(vec![ExchangeDelegate {
                subagent_id: "sub-preserved".to_owned(),
                child_thread_id: None,
                origin: "app_owned".to_owned(),
                native_lineage: false,
                driver: Some("codex".to_owned()),
                provider_instance_id: None,
                status: "running".to_owned(),
                started_at: Some("2026-01-01T00:00:01Z".to_owned()),
                completed_at: None,
                updated_at: "2026-01-01T00:00:02Z".to_owned(),
                completion_delivery_state: None,
                parent_provider_thread_id: None,
                child_provider_thread_id: None,
                child_link: None,
                child_title: None,
                child_deleted: None,
                child_native_sessions: Vec::new(),
            }]),
        };

        let rendered = render_exchange_human(&view, 1800);
        assert!(
            rendered.len() <= 1800,
            "rendered {} bytes > 1800",
            rendered.len()
        );
        assert!(
            rendered.contains("[output truncated to 1800 bytes]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Host delegates (basis: t3-projection"),
            "{rendered}"
        );
        assert!(rendered.contains("sub-preserved"), "{rendered}");
        assert!(
            rendered.contains("Note: Truncated: 2 operator prompt(s) outside window."),
            "{rendered}"
        );
    }
}
