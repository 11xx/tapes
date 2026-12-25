//! Human-readable renderers for brief, endings, lineage, and stats views.

use agent_tapes_core::brief::{Brief, OpenCall, OpenChild, TAIL_TEXT_CHARS};
use agent_tapes_core::bundle::GitContext;
use agent_tapes_core::endings::{Ending, EndingsReport};
use agent_tapes_core::lineage::{ChildRef, LineageView};
use agent_tapes_core::model::{human_timestamp, speaker, LiveState, TurnKind};
use agent_tapes_core::stats::{
    AssistantTurnDurations, Coverage, LineageStats, StatsView, TimeStats, ToolNameStats, ToolStats,
    TurnKindCounts, UsageStats, Warning,
};
use agent_tapes_core::usage::TurnCoverage;

use super::transcript::{render_notes, render_truncation_notes};
use super::usage::{
    coverage_label, render_accounting, render_completeness, render_cost, render_estimate_lines,
    render_measurement_coverage, render_model_usage, render_tokens,
};
use super::{print_diagnostics, source_harness};

fn coverage_name(coverage: TurnCoverage) -> &'static str {
    match coverage {
        TurnCoverage::Session => "session",
        TurnCoverage::ReadWindow => "read-window",
    }
}

pub(crate) fn print_stats_summary(summary: &agent_tapes_core::stats_summary::StatsSummary) {
    println!(
        "active: {}ms, {} stretches, idle threshold {}ms",
        summary.active, summary.stretches, summary.idle_threshold
    );
    println!(
        "Recorded tool usage: {} selected, {} read, {} failed",
        summary.selected,
        summary.read,
        summary.failed.len()
    );
    for (harness, tools) in &summary.by_harness {
        println!(
            "{harness}: {} calls, {} results, {} complete pairs, {} incomplete, {} recorded errors",
            tools.calls,
            tools.results,
            tools.paired,
            tools.incomplete.total(),
            tools.errors
        );
        for row in &tools.by_name {
            println!(
                "  {}: {} calls, {} paired, {} errors",
                row.name, row.calls, row.paired, row.errors
            );
        }
    }
    for (harness, kinds) in &summary.kinds_by_harness {
        if !kinds.unobserved.is_empty() {
            println!(
                "{harness}: no session read holds a turn of {}, which the harness can record",
                kinds
                    .unobserved
                    .iter()
                    .map(|kind| kind.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    for session in &summary.sessions {
        println!(
            "  {} ({}): {} coverage",
            session.session.id,
            source_harness(&session.session.source),
            coverage_name(session.coverage.turns)
        );
    }
    for failure in &summary.failed {
        println!(
            "Unread {} ({}): {}",
            failure.id, failure.harness, failure.error
        );
    }
    print_diagnostics(
        summary.scan_truncated,
        summary.scanned,
        &summary.unreadable,
        &summary.unsearched,
        &summary.partial_search,
        &summary.unavailable,
    );
}

/// The continuation's own reading order: which session this is, where it
/// worked, where it stopped, what it left open, and what it last said. A fact
/// the recording does not carry has no line, so what is printed is what the
/// read established.
pub(crate) fn render_brief(brief: &Brief) -> String {
    let mut out = format!(
        "session: {} {}",
        source_harness(&brief.session.source),
        brief.session.id
    );
    match (&brief.session.title, &brief.session.derived_title) {
        (Some(title), _) => out.push_str(&format!(" {title}")),
        (None, Some(hint)) => out.push_str(&format!(" ~{hint}")),
        (None, None) => {}
    }
    out.push_str(&match brief.session.live {
        Some(LiveState::Working) => " [working]".to_owned(),
        Some(LiveState::Idle) => " [idle]".to_owned(),
        None => String::new(),
    });
    out.push('\n');

    out.push_str("working set: ");
    match &brief.working_set.directory {
        Some(directory) => {
            out.push_str(&directory.display().to_string());
            if !brief.working_set.directory_exists {
                out.push_str(" (gone)");
            }
        }
        None => out.push('-'),
    }
    if let Some(git) = &brief.working_set.git {
        out.push_str(&render_git(git));
    }
    out.push('\n');

    out.push_str(&format!(
        "ending: {}",
        brief
            .ending
            .last_turn
            .as_ref()
            .map_or_else(|| "-".to_owned(), |turn| speaker(&turn.role, turn.kind))
    ));
    for fact in &brief.ending.facts {
        out.push_str(&format!(" {}", fact.label()));
    }
    if !brief.ending.incomplete.is_empty() {
        out.push_str(&format!(
            " [incomplete: {}]",
            brief
                .ending
                .incomplete
                .iter()
                .map(|limit| limit.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push('\n');

    for call in &brief.in_flight.calls_without_result {
        out.push_str(&render_open_call(call));
    }
    for child in &brief.in_flight.children {
        out.push_str(&render_open_child(child));
    }

    out.push_str("tail:\n");
    for entry in &brief.tail {
        let heading = [
            Some(speaker(&entry.role, entry.kind)),
            Some(format!("#{}", entry.ordinal)),
            entry.ts.map(human_timestamp),
            entry
                .truncated
                .then(|| format!("cut at {TAIL_TEXT_CHARS} characters")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        out.push_str(&format!("[{heading}]\n{}\n", entry.text));
    }

    render_truncation_notes(&mut out, &brief.truncation);
    render_notes(&mut out, &brief.notes);
    out
}

fn render_git(git: &GitContext) -> String {
    let mut rendered = String::new();
    if let Some(head) = &git.head {
        rendered.push_str(&format!(" head {head}"));
    }
    if let Some(branch) = &git.branch {
        rendered.push_str(&format!(" branch {branch}"));
    }
    rendered
}

fn render_open_call(call: &OpenCall) -> String {
    let mut rendered = format!(
        "in flight: call {} {} #{}",
        call.name.as_deref().unwrap_or("-"),
        call.call_id.as_deref().unwrap_or("-"),
        call.ordinal
    );
    if let Some(ts) = call.ts {
        rendered.push_str(&format!(" {}", human_timestamp(ts)));
    }
    rendered.push('\n');
    rendered
}

fn render_open_child(child: &OpenChild) -> String {
    let mut rendered = format!(
        "in flight: child {} {}",
        child.reference,
        child.role.as_deref().unwrap_or("-")
    );
    for (label, stamp) in [
        ("spawned", child.spawned_at),
        ("completed", child.completed_at),
    ] {
        rendered.push_str(&format!(
            " {label} {}",
            stamp.map_or_else(|| "-".to_owned(), human_timestamp)
        ));
    }
    rendered.push_str(&format!(
        " status {}",
        child.disposition.as_deref().unwrap_or("-")
    ));
    if !child.resolved {
        rendered.push_str(" unresolved");
    }
    rendered.push('\n');
    rendered
}

/// One line per session: what it is, what it ends on, and what the read could
/// not establish. A fact the read did not establish has no name on the line,
/// and an empty fact list is the answer that the read established none.
pub(crate) fn render_endings(report: &EndingsReport) -> String {
    report.endings.iter().map(render_ending).collect()
}

fn render_ending(ending: &Ending) -> String {
    let mut out = format!(
        "{} {} {} {}",
        ending.session.id,
        source_harness(&ending.session.source),
        ending
            .session
            .last_activity_at
            .map_or_else(|| "unavailable".to_owned(), human_timestamp),
        ending
            .last_turn
            .as_ref()
            .map_or_else(|| "-".to_owned(), |turn| speaker(&turn.role, turn.kind))
    );
    if !ending.facts.is_empty() {
        out.push(' ');
        out.push_str(
            &ending
                .facts
                .iter()
                .map(|fact| fact.label())
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    if !ending.incomplete.is_empty() {
        out.push_str(&format!(
            " [incomplete: {}]",
            ending
                .incomplete
                .iter()
                .map(|limit| limit.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(children) = ending
        .lineage
        .as_ref()
        .map(|lineage| lineage.children)
        .filter(|children| *children > 0)
    {
        out.push_str(&format!(" [children: {children}]"));
    }
    out.push('\n');
    for entry in ending.tail.iter().flatten() {
        let heading = [
            Some(speaker(&entry.role, entry.kind)),
            Some(format!("#{}", entry.ordinal)),
            entry.ts.map(human_timestamp),
            entry.truncated.then(|| "cut at 400 characters".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        out.push_str(&format!("  [{heading}]\n"));
        for line in entry.text.lines() {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out
}

/// One line for the session, one for a recorded parent or fork, and one per
/// child. A relationship the store does not record has no line, and an empty
/// child list is the answer that the store records none.
pub(crate) fn render_lineage(lineage: &LineageView) -> String {
    let mut out = format!(
        "session: {} {}",
        source_harness(&lineage.session.source),
        lineage.session.id
    );
    if let Some(model) = &lineage.session.model {
        out.push_str(&format!(" {}", model.identity()));
    }
    out.push('\n');
    if let Some(parent) = &lineage.lineage.parent {
        out.push_str(&format!(
            "parent: {} ({}){}\n",
            parent.native_id,
            parent.source,
            if parent.resolved { "" } else { " unresolved" }
        ));
    }
    if let Some(forked_from) = &lineage.lineage.forked_from {
        out.push_str(&format!("forked from: {forked_from}\n"));
    }
    for child in &lineage.lineage.children {
        out.push_str(&render_child(child));
    }
    render_truncation_notes(&mut out, &lineage.truncation);
    render_notes(&mut out, &lineage.notes);
    out
}

fn render_child(child: &ChildRef) -> String {
    let mut rendered = format!("child: {}", child.role.as_deref().unwrap_or("-"));
    rendered.push_str(&format!(" {}", child.reference));
    if let Some(session_id) = &child.session_id {
        if session_id != &child.reference {
            rendered.push_str(&format!(" ({session_id})"));
        }
    }
    if let Some(model) = &child.model {
        rendered.push_str(&format!(" {model}"));
    }
    for (label, stamp) in [
        ("spawned", child.spawned_at),
        ("completed", child.completed_at),
    ] {
        rendered.push_str(&format!(
            " {label} {}",
            stamp.map_or_else(|| "-".to_owned(), human_timestamp)
        ));
    }
    rendered.push_str(&format!(
        " status {}",
        child.disposition.as_deref().unwrap_or("-")
    ));
    if !child.resolved {
        rendered.push_str(" unresolved");
    }
    if let Some(owner) = &child.carried_from {
        rendered.push_str(&format!(" carried from {owner}"));
    }
    rendered.push('\n');
    rendered
}

/// One line per group, in the order the JSON carries them, and a group the
/// read holds nothing for has no line at all. The tool table is the only
/// multi-line group.
pub(crate) fn render_stats(stats: &StatsView) -> String {
    let mut out = format!(
        "session: {} {}",
        source_harness(&stats.session.source),
        stats.session.id
    );
    if let Some(model) = &stats.session.model {
        out.push_str(&format!(" {}", model.identity()));
    }
    out.push('\n');
    out.push_str(&format!("coverage: {}\n", render_coverage(&stats.coverage)));
    out.push_str(&format!("turns: {}\n", render_turn_kinds(&stats.turns)));
    if let Some(kinds) = &stats.kinds {
        out.push_str(&render_declaration(kinds));
    }
    out.push_str(&format!("tools: {}\n", render_tools(&stats.tools)));
    if stats.tools.incomplete.total() > 0 {
        out.push_str(&format!(
            "incomplete: {}\n",
            render_incomplete(&stats.tools)
        ));
    }
    if !stats.tools.by_name.is_empty() {
        out.push_str("NAME\tCALLS\tPAIRED\tERRORS\tTOTAL MS\tMAX MS\tTIMED\n");
        for tool in &stats.tools.by_name {
            out.push_str(&render_tool_name(tool));
        }
    }
    if let Some(durations) = &stats.durations_ms {
        out.push_str(&format!("durations: {}\n", render_time(durations)));
    }
    if let Some(turns) = &stats.assistant_turns_ms {
        out.push_str(&format!(
            "assistant turns: {}\n",
            render_assistant_turns(turns)
        ));
    }
    if let Some(usage) = &stats.usage {
        render_usage_stats(&mut out, usage);
    }
    if let Some(lineage) = &stats.lineage {
        out.push_str(&format!("children: {}\n", render_children(lineage)));
    }
    if !stats.warnings.is_empty() {
        out.push_str(&format!(
            "warnings: {}\n",
            stats
                .warnings
                .iter()
                .map(|warning| warning_label(*warning))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    render_truncation_notes(&mut out, &stats.coverage.truncation);
    out
}

fn render_coverage(coverage: &Coverage) -> String {
    let turns = match coverage.turns {
        TurnCoverage::Session => "turns cover the whole session",
        TurnCoverage::ReadWindow => "turns cover the bounded read window",
    };
    format!("{turns}, durations cover complete pairs only")
}

/// The total, then the kinds the read reached. A kind with no turn is a kind
/// the session did not record.
fn render_turn_kinds(turns: &TurnKindCounts) -> String {
    let counted = [
        ("operator", turns.operator),
        ("assistant", turns.assistant),
        ("tool", turns.tool),
        ("reasoning", turns.reasoning),
        ("control", turns.control),
        ("ambient", turns.ambient),
        ("notice", turns.notice),
        ("unknown", turns.unknown),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .map(|(name, count)| format!("{count} {name}"))
    .collect::<Vec<_>>();
    std::iter::once(format!("{} total", turns.total))
        .chain(counted)
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_tools(tools: &ToolStats) -> String {
    format!(
        "{} calls, {} results, {} paired, {} errors",
        tools.calls, tools.results, tools.paired, tools.errors
    )
}

fn render_incomplete(tools: &ToolStats) -> String {
    [
        ("no-result-in-read", tools.incomplete.no_result_in_read),
        (
            "call-before-read-bound",
            tools.incomplete.call_before_read_bound,
        ),
        ("call-not-recorded", tools.incomplete.call_not_recorded),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .map(|(name, count)| format!("{count} {name}"))
    .collect::<Vec<_>>()
    .join(", ")
}

fn render_tool_name(tool: &ToolNameStats) -> String {
    let (total, max, count) = tool.duration_ms.map_or_else(
        || (String::new(), String::new(), String::new()),
        |durations| {
            (
                durations.total.to_string(),
                durations.max.to_string(),
                durations.count.to_string(),
            )
        },
    );
    format!(
        "{}\t{}\t{}\t{}\t{total}\t{max}\t{count}\n",
        tool.name, tool.calls, tool.paired, tool.errors
    )
}

fn render_time(durations: &TimeStats) -> String {
    [
        ("recorded span", durations.recorded_span),
        ("active", durations.active),
        ("idle threshold", durations.idle_threshold),
        ("in tool", durations.in_tool),
        ("longest gap between turns", durations.between_turns_max),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.map(|value| format!("{name} {value}ms")))
    .chain(
        durations
            .stretches
            .map(|count| format!("{count} stretches")),
    )
    .chain(std::iter::once(format!(
        "{} turns with timestamps",
        durations.count_with_timestamps
    )))
    .collect::<Vec<_>>()
    .join(", ")
}

/// One assistant record's wall clock against the record before it, counted
/// into the distribution beside the read's tool clock.
fn render_assistant_turns(durations: &AssistantTurnDurations) -> String {
    format!(
        "{} measured, median {}ms, p90 {}ms, max {}ms",
        durations.count, durations.median, durations.p90, durations.max
    )
}

fn render_usage_stats(out: &mut String, usage: &UsageStats) {
    render_measurement_coverage(
        out,
        coverage_label(usage.accounting.as_ref()),
        &usage.measurement_coverage,
    );
    for reason in &usage.measurement_incomplete {
        out.push_str(&format!("measurement incomplete: {reason}\n"));
    }
    if let Some(tokens) = &usage.tokens {
        out.push_str(&format!("tokens: {}\n", render_tokens(tokens)));
    }
    if let Some(cost) = &usage.cost {
        out.push_str(&format!("cost: {}\n", render_cost(cost)));
    }
    if let Some(estimate) = &usage.list_price_estimate {
        out.push_str(&render_estimate_lines("", estimate));
    }
    render_completeness(out, "", &usage.measurement_completeness);
    if let Some(accounting) = &usage.accounting {
        out.push_str(&format!("accounting: {}\n", render_accounting(accounting)));
    }
    for model in usage.by_model.iter().flatten() {
        out.push_str(&render_model_usage(model));
    }
    let cache = [
        ("read", usage.cache_read_ratio),
        ("write", usage.cache_write_ratio),
    ]
    .into_iter()
    .filter_map(|(name, ratio)| ratio.map(|ratio| format!("{name} {ratio:.4}")))
    .collect::<Vec<_>>();
    if !cache.is_empty() {
        out.push_str(&format!(
            "cache of input plus cache read plus cache write: {}\n",
            cache.join(", ")
        ));
    }
}

fn render_children(lineage: &LineageStats) -> String {
    let dispositions = lineage
        .by_disposition
        .iter()
        .map(|(disposition, count)| format!("{count} {disposition}"))
        .collect::<Vec<_>>();
    std::iter::once(format!("{} recorded", lineage.children))
        .chain(std::iter::once(format!("{} resolved", lineage.resolved)))
        .chain(dispositions)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The kinds a harness cannot record, so their zeros are not read as
/// observations, and the default its reader gives a user turn.
fn render_declaration(kinds: &agent_tapes_core::model::KindDeclaration) -> String {
    let mut out = String::new();
    let unrecordable = TurnKind::ALL
        .into_iter()
        .filter(|kind| !kinds.recordable.keeps(*kind))
        .map(TurnKind::label)
        .collect::<Vec<_>>();
    if !unrecordable.is_empty() {
        out.push_str(&format!(
            "not recordable by this harness: {}\n",
            unrecordable.join(", ")
        ));
    }
    if let Some(default) = &kinds.user_default {
        out.push_str(&format!(
            "user turns without evidence: {}, because {}\n",
            default.kind.label(),
            default.basis
        ));
    }
    out
}

fn warning_label(warning: Warning) -> &'static str {
    match warning {
        Warning::ReadWindow => "read-window",
        Warning::TailWindow => "tail-window",
        Warning::KindUnknown => "kind-unknown",
        Warning::KindUndeclared => "kind-undeclared",
        Warning::IncompletePairs => "incomplete-pairs",
        Warning::NoTimestamps => "no-timestamps",
    }
}
