//! Human-readable transcript and tool-event rendering.

use agent_tapes_core::event::{EventKind, EventRecord, EventTranscript, Incomplete};
use agent_tapes_core::model::{
    human_bytes, human_speaker, human_timestamp, ReadEvidence, Session, SourceBound, SourceKind,
    Transcript, Truncation, Turn,
};

use super::{live_marker, replica_marker};
use crate::{self_token, t3_reference};

pub(crate) fn print_events(events: &EventTranscript, by_latest: bool) {
    let mut out = String::new();
    if events.session.live.is_some() || by_latest {
        out.push_str(&format!(
            "# {} {}{}\n",
            events.session.harness(),
            events.session.id,
            live_marker(&events.session)
        ));
    }
    for event in &events.events {
        out.push_str(&render_event(event));
        out.push('\n');
    }
    if by_latest {
        render_latest_note(&mut out, &events.session);
    }
    render_truncation_notes(&mut out, &events.truncation);
    render_notes(&mut out, &events.notes);
    print!("{out}");
}

pub(crate) fn render_event(record: &EventRecord) -> String {
    let kind = match record.event.kind {
        EventKind::ToolCall => "tool-call",
        EventKind::ToolResult => "tool-result",
    };
    let heading = record.ts.map_or_else(
        || format!("[{kind} #{}]", record.ordinal),
        |ts| format!("[{kind} #{} {}]", record.ordinal, human_timestamp(ts)),
    );
    let outcome = match (&record.duration_ms, &record.incomplete, &record.pair) {
        (Some(duration), _, _) => format!("{duration}ms"),
        (_, Some(incomplete), _) => incomplete_label(incomplete).to_owned(),
        (_, _, Some(_)) => "paired".to_owned(),
        _ => "-".to_owned(),
    };
    let mut rendered = format!(
        "{heading} {} {} {} {outcome}",
        record.event.name.as_deref().unwrap_or("-"),
        record.event.call_id.as_deref().unwrap_or("-"),
        record.event.status.as_deref().unwrap_or("-")
    );
    for invocation in &record.event.invocations {
        rendered.push_str(&format!(
            " declared:{}",
            invocation.program.as_deref().unwrap_or("unknown")
        ));
    }
    for consumption in &record.event.artifact_consumptions {
        rendered.push_str(&format!(" artifact:{:?}", consumption.status));
    }
    rendered
}

fn incomplete_label(incomplete: &Incomplete) -> &'static str {
    match incomplete {
        Incomplete::NoResultInRead => "no-result-in-read",
        Incomplete::CallBeforeReadBound => "call-before-read-bound",
        Incomplete::CallNotRecorded => "call-not-recorded",
    }
}

pub(crate) fn print_transcript(
    transcript: &Transcript,
    by_latest: bool,
    selected_by: Option<&str>,
) {
    print!("{}", render_transcript(transcript, by_latest, selected_by));
}

/// The human render carries the same partiality signals the JSON does, framed
/// with top and bottom `#` summary lines so piping through `| head` or `| tail`
/// never hides truncation, coverage gaps, or footer notes.
fn render_transcript(
    transcript: &Transcript,
    by_latest: bool,
    selected_by: Option<&str>,
) -> String {
    let mut footer = String::new();
    render_footer(&mut footer, transcript, by_latest, selected_by);
    let note_count = count_footer_notes(&footer);
    let first_ord = transcript.turns.first().map(|turn| turn.ordinal);
    let last_ord = transcript.turns.last().map(|turn| turn.ordinal);
    let whole_read = transcript.read.as_ref().is_some_and(|read| {
        read.projection_options
            .iter()
            .any(|option| option == "full")
    });
    let mut out = render_show_header(&transcript.session);
    out.push_str(&render_show_summary_line(
        transcript,
        transcript.turns.len(),
        first_ord,
        last_ord,
        whole_read,
        Some(note_count),
    ));
    for turn in &transcript.turns {
        out.push_str(&render_turn(turn));
    }
    out.push_str(&footer);
    out.push_str(&render_show_summary_line(
        transcript,
        transcript.turns.len(),
        first_ord,
        last_ord,
        whole_read,
        None,
    ));
    out
}

pub(crate) fn render_show_header(session: &Session) -> String {
    let launch = session.launch.map_or_else(String::new, |launch| {
        format!(" [launch: {}]", launch.as_str())
    });
    format!(
        "# {} {}{}{}{}\n",
        session.harness(),
        session.id,
        launch,
        live_marker(session),
        replica_marker(session)
    )
}

pub(crate) fn count_footer_notes(footer: &str) -> usize {
    footer
        .lines()
        .filter(|line| line.starts_with("Note: "))
        .count()
}

fn short_gap_tag(reason: &str) -> &str {
    let head = reason.split_once(": ").map_or(reason, |(tag, _)| tag);
    if head.len() <= 48 {
        head
    } else {
        let mut end = 48;
        while end > 0 && !head.is_char_boundary(end) {
            end -= 1;
        }
        &head[..end]
    }
}

fn summarize_gap_reasons(read: Option<&ReadEvidence>, max_items: usize) -> String {
    let Some(read) = read else {
        return String::new();
    };
    let mut distinct = Vec::new();
    for gap in &read.gaps {
        if !distinct.iter().any(|seen: &String| seen == &gap.reason) {
            distinct.push(gap.reason.clone());
        }
    }
    if distinct.is_empty() {
        return String::new();
    }
    let shown = distinct.iter().take(max_items).cloned().collect::<Vec<_>>();
    let extra = distinct.len().saturating_sub(max_items);
    if extra > 0 {
        format!("{}, +{extra} more", shown.join("; "))
    } else {
        shown.join("; ")
    }
}

pub(crate) fn summarize_gap_tags(read: Option<&ReadEvidence>) -> String {
    let Some(read) = read else {
        return String::new();
    };
    let mut distinct = Vec::new();
    for gap in &read.gaps {
        let tag = short_gap_tag(&gap.reason);
        if !distinct.contains(&tag) {
            distinct.push(tag);
        }
    }
    if distinct.is_empty() {
        return String::new();
    }
    let shown = distinct.iter().take(2).copied().collect::<Vec<_>>();
    let extra = distinct.len().saturating_sub(2);
    if extra > 0 {
        format!("{}, +{extra}", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

pub(crate) fn render_show_summary_line(
    transcript: &Transcript,
    shown_count: usize,
    first_ord: Option<usize>,
    last_ord: Option<usize>,
    whole_read: bool,
    notes_below: Option<usize>,
) -> String {
    let span = match (first_ord, last_ord) {
        (Some(first), Some(last)) if first == last => format!("#{first}"),
        (Some(first), Some(last)) => format!("#{first}..#{last}"),
        _ => String::new(),
    };
    let mut segments = Vec::new();
    let turns_part = if let Some(window) = &transcript.truncation.window {
        let total = window.returned + window.omitted;
        let of_total = if window.omitted_exact {
            format!("of {total}")
        } else {
            format!("of >= {total}")
        };
        if span.is_empty() {
            format!("turns: {shown_count} {of_total}")
        } else {
            format!("turns: {shown_count} {of_total} ({span})")
        }
    } else if let Some(range) = &transcript.truncation.range {
        let mut omitted = Vec::new();
        if range.omitted_before > 0 {
            omitted.push(format!("{} earlier", range.omitted_before));
        }
        if range.omitted_after > 0 {
            omitted.push(format!("{} later", range.omitted_after));
        }
        let omitted = omitted.join(", ");
        if span.is_empty() {
            format!("turns: 0 ({omitted} omitted)")
        } else {
            format!("turns: {shown_count} ({span}; {omitted} omitted)")
        }
    } else if span.is_empty() {
        format!("turns: {shown_count}")
    } else {
        format!("turns: {shown_count} ({span})")
    };
    segments.push(turns_part);

    if let Some(projection) = &transcript.projection {
        let omitted_total: usize = projection.omitted.values().sum();
        if omitted_total > 0 {
            segments.push(format!(
                "kept: {} ({omitted_total} omitted by kind)",
                projection.kept_summary()
            ));
        } else {
            segments.push(format!("kept: {}", projection.kept_summary()));
        }
    }

    let mut partial_parts = Vec::new();
    for bound in &transcript.truncation.source {
        match bound {
            SourceBound::FileTail { bytes } => partial_parts.push(format!(
                "final {} read (pass --full or --turns)",
                human_bytes(*bytes)
            )),
            SourceBound::RecordPage { records, of } => {
                partial_parts.push(format!("newest {records} {of} fetched (pass --full)"))
            }
            SourceBound::TurnText { turns, chars } => {
                let noun = if *turns == 1 { "turn" } else { "turns" };
                partial_parts.push(format!("text cut at {chars} chars on {turns} {noun}"));
            }
            SourceBound::InputCoverage { gaps } => {
                let noun = if *gaps == 1 { "gap" } else { "gaps" };
                let tags = summarize_gap_tags(transcript.read.as_ref());
                if tags.is_empty() {
                    partial_parts.push(format!("{gaps} coverage {noun}"));
                } else {
                    partial_parts.push(format!("{gaps} coverage {noun} ({tags})"));
                }
            }
        }
    }
    if let Some(window) = &transcript.truncation.window {
        if window.omitted_exact {
            partial_parts.push("windowed (pass --tail all or --turns)".to_owned());
        } else {
            partial_parts.push("window stopped early (pass larger --tail or --full)".to_owned());
        }
    }
    if !partial_parts.is_empty() {
        segments.push(format!("partial: {}", partial_parts.join("; ")));
    } else if whole_read {
        segments.push("whole recording".to_owned());
    } else if transcript.session.source.kind == SourceKind::SuppliedExport {
        segments.push("supplied input (all read turns)".to_owned());
    } else {
        segments.push("all read turns".to_owned());
    }

    if let Some(count) = notes_below {
        if count > 0 {
            let noun = if count == 1 { "note" } else { "notes" };
            segments.push(format!("{count} {noun} below"));
        }
    }
    format!("# {}\n", segments.join(" | "))
}

pub(crate) fn render_header(session: &Session, by_latest: bool) -> String {
    if session.live.is_some()
        || by_latest
        || session.source.replica.is_some()
        || session.launch.is_some()
    {
        render_show_header(session)
    } else {
        String::new()
    }
}

pub(crate) fn render_turn(turn: &Turn) -> String {
    let role = human_speaker(turn);
    let mut text = turn.text.clone();
    for part in &turn.parts {
        if let agent_tapes_core::content::ContentPart::FileReference { reference, .. } = part {
            let availability = reference.body_availability.map_or_else(
                || "unknown".to_owned(),
                |availability| serde_json::to_string(&availability).unwrap_or_default(),
            );
            text.push_str(&format!(
                "\nfile-reference: {}; body: {}",
                reference.path.as_deref().unwrap_or("(unnamed)"),
                availability.trim_matches('"'),
            ));
            if let Some(size) = &reference.recorded_size {
                text.push_str(&format!("; recorded size: {size}"));
            }
            if let Some(lines) = &reference.body_lines {
                text.push_str(&format!("; lines: {}-{}", lines.start, lines.end));
            }
            if let Some(total) = reference.total_lines {
                text.push_str(&format!("; total lines: {total}"));
            }
        }
    }
    for part in &turn.parts {
        if let agent_tapes_core::content::ContentPart::StructuredArtifact {
            descriptor,
            native_kind,
            ..
        } = part
        {
            if native_kind == "attachment/prompt_snapshot" {
                text.push_str(&format!(
                    "\nprompt-snapshot: {}; body: reference-only",
                    descriptor.text
                ));
            }
        }
    }
    if let Some(coverage) = &turn.coverage {
        if let Some(reason) = &coverage.omitted_reason {
            if reason.starts_with("attachment ") {
                text.push_str(&format!(
                    "\ncontent-coverage: {}",
                    serde_json::to_string(coverage).unwrap_or_default()
                ));
            }
        }
    }
    let mut rendered = match turn.ts {
        Some(ts) => format!(
            "[{role} #{} {}]\n{}\n",
            turn.ordinal,
            human_timestamp(ts),
            text
        ),
        None => format!("[{role} #{}]\n{}\n", turn.ordinal, text),
    };
    if turn.text_truncated == Some(true) {
        if let Some(original) = turn.text_chars {
            rendered.push_str(&format!(
                "[{} characters omitted]\n",
                original.saturating_sub(turn.text.chars().count())
            ));
        }
    }
    rendered
}

/// Everything a transcript's human render says after its turns.
pub(crate) fn render_footer(
    out: &mut String,
    transcript: &Transcript,
    by_latest: bool,
    selected_by: Option<&str>,
) {
    if transcript.session.start_uncertain {
        out.push_str(&format!(
            "Note: The recorded start could not be read; {} is the earliest record reached, and the \
             session began at or before it.\n",
            transcript
                .session
                .started_at
                .map_or_else(|| "unavailable".to_owned(), human_timestamp)
        ));
    }
    render_activity_note(out, transcript);
    if by_latest {
        render_latest_note(out, &transcript.session);
    }
    render_truncation_notes_with_read(out, &transcript.truncation, transcript.read.as_ref());
    if let Some(projection) = &transcript.projection {
        let drop =
            selected_by.map_or_else(String::new, |flag| format!(" Drop {flag} to see them."));
        out.push_str(&format!(
            "Note: Only {} turns are shown; turns omitted by kind: {}.{drop}\n",
            projection.kept_summary(),
            projection.omitted_summary()
        ));
    }
    render_read_notes(out, transcript);
    render_notes(out, &transcript.notes);
}

fn render_read_notes(out: &mut String, transcript: &Transcript) {
    if let Some(terminal) = &transcript.terminal {
        let label = terminal.payload_type.as_deref().map_or_else(
            || terminal.record_type.clone(),
            |kind| format!("{}/{}", terminal.record_type, kind),
        );
        out.push_str(&format!(
            "Note: The newest terminal observation is `{label}`; recorded stop evidence does not say whether the session is stopped now.\n"
        ));
        if let Some(message) = &terminal.message {
            out.push_str(&format!("Terminal message: {}\n", message.text));
        }
    }
    if let Some(text_tail) = &transcript.text_tail {
        if let Some(reason) = text_tail.empty_reason {
            let reason = match reason {
                agent_tapes_core::model::EmptyTextTailReason::NoOperatorAssistantTextInRead => {
                    "the bounded read held no operator or assistant text"
                }
                agent_tapes_core::model::EmptyTextTailReason::ZeroRequestedTail => {
                    "the requested text tail was zero"
                }
                agent_tapes_core::model::EmptyTextTailReason::EmptyCompleteProjection => {
                    "the complete projection held no operator or assistant text"
                }
            };
            out.push_str(&format!("Note: The text tail is empty: {reason}.\n"));
        }
    }
    if let Some(read) = &transcript.read {
        let ranges = read
            .ranges
            .iter()
            .map(|range| {
                format!(
                    "{:?} [{}..{})",
                    range.kind, range.span.start, range.span.end
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "Read evidence: source length {} bytes; configured bound {}; ranges: {ranges}.\n",
            read.source_length,
            human_bytes(read.configured_bound)
        ));
    }
}

/// Name what to pass to reach the session before the one `--latest` picked:
/// `self` when that session is the caller's own, its id otherwise.
pub(crate) fn render_latest_note(out: &mut String, session: &Session) {
    let own = self_token::detect(|variable| std::env::var(variable).ok())
        .is_ok_and(|detected| detected.id == session.id);
    if own {
        out.push_str(
            "Note: --latest picked the newest session in scope, which is this one. Pass --exclude self to reach the one before it.\n",
        );
    } else {
        out.push_str(&format!(
            "Note: --latest picked the newest session in scope. Pass --exclude {} to reach the one before it.\n",
            session.id
        ));
    }
}

pub(crate) fn render_notes(out: &mut String, notes: &[String]) {
    for note in notes {
        out.push_str(&format!("Note: {note}\n"));
    }
}

/// When `--origin person` omits operator turns solely because the native
/// recording carried no recorded `Turn.origin`, report how many lacked native
/// origin and, for a T3-annotated session, point explicitly to
/// `tapes exchange <thread-link>`. Never mutates native `Turn.origin`.
pub(crate) fn append_origin_person_note(
    transcript: &mut Transcript,
    installed: bool,
    resolved_t3: Option<&agent_tapes_core::model::T3Thread>,
) {
    let Some(projection) = &transcript.projection else {
        return;
    };
    if projection.origin != Some(agent_tapes_core::model::OperatorOrigin::Person) {
        return;
    }
    let omitted_without_origin = projection.operator_without_origin();
    if omitted_without_origin == 0 {
        return;
    }
    let (noun, verb) = if omitted_without_origin == 1 {
        ("turn", "was")
    } else {
        ("turns", "were")
    };
    let t3_link = transcript
        .session
        .t3
        .as_ref()
        .map(|t| t.link.clone())
        .or_else(|| resolved_t3.map(|t| t.link.clone()))
        .or_else(|| {
            installed
                .then(|| t3_reference::thread_for_session(&transcript.session))
                .flatten()
                .map(|t| t.link)
        });
    let mut note = format!(
        "{omitted_without_origin} operator {noun} carried no recorded native origin and {verb} omitted by --origin person."
    );
    if let Some(link) = t3_link {
        note.push_str(&format!(
            " For T3 Code's host-recorded operator prompts, run: tapes exchange {link}"
        ));
    }
    transcript.notes.push(note);
}

/// Each cause of truncation gets its own note, and each note recommends only
/// a recovery that reaches the omitted content: a window is reopened wider, a
/// source bound is the reader's own limit and nothing through `tapes` passes
/// it.
pub(crate) fn render_truncation_notes(out: &mut String, truncation: &Truncation) {
    render_truncation_notes_with_read(out, truncation, None);
}

fn render_truncation_notes_with_read(
    out: &mut String,
    truncation: &Truncation,
    read: Option<&ReadEvidence>,
) {
    if let Some(window) = &truncation.window {
        let total = window.returned + window.omitted;
        if window.omitted_exact {
            out.push_str(&format!(
                "Note: Showing the last {} of {total} turns; {} earlier turns fall outside the {}-turn window. \
                 Use --tail {total} (or --tail all) to see them, or `tapes export` for every turn the reader can reach.\n",
                window.returned, window.omitted, window.bound
            ));
        } else {
            out.push_str(&format!(
                "Note: Showing the last {} of at least {total} turns; the read stopped once the {}-turn window \
                 was full, so older turns were not fetched and ordinals count from the oldest fetched. \
                 A larger --tail, --full, or `tapes export` fetches further back.\n",
                window.returned, window.bound
            ));
        }
    }
    if let Some(range) = &truncation.range {
        let spec = match range.last {
            Some(last) => format!("{}..{last}", range.first),
            None => format!("{}..", range.first),
        };
        let mut omitted = Vec::new();
        if range.omitted_before > 0 {
            omitted.push(format!("{} earlier", range.omitted_before));
        }
        if range.omitted_after > 0 {
            omitted.push(format!("{} later", range.omitted_after));
        }
        out.push_str(&format!(
            "Note: Showing --turns {spec}; {} turn(s) fall outside the requested range. \
             Drop --turns or widen the range to see them.\n",
            omitted.join(" and ")
        ));
    }
    for bound in &truncation.source {
        match bound {
            SourceBound::FileTail { bytes } => out.push_str(&format!(
                "Note: Only the final {} of the recording was read; earlier records are beyond \
                 what --tail or `tapes export` can reach, and --full, --turns, or a larger --read-bytes reaches them.\n",
                human_bytes(*bytes)
            )),
            SourceBound::RecordPage { records, of } => out.push_str(&format!(
                "Note: Only the newest {records} {of} were fetched from the store; anything \
                 older was not read, and no window reaches it (pass --full to read every message).\n"
            )),
            SourceBound::TurnText { turns, chars } => {
                let (noun, verb) = if *turns == 1 {
                    ("turn", "carries")
                } else {
                    ("turns", "carry")
                };
                out.push_str(&format!(
                    "Note: {turns} {noun} {verb} text cut at {chars} characters by the store read.\n"
                ));
            }
            SourceBound::InputCoverage { gaps } => {
                let reasons = summarize_gap_reasons(read, 3);
                if reasons.is_empty() {
                    out.push_str(&format!(
                        "Note: The supplied input has {gaps} explicit coverage gap(s); this transcript is a known projection, not a complete collection.\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "Note: The supplied input has {gaps} explicit coverage gap(s) ({reasons}); this transcript is a known projection, not a complete collection.\n"
                    ));
                }
            }
        }
    }
}

fn render_activity_note(out: &mut String, transcript: &Transcript) {
    // When `--turns` explicitly omitted later turns, the newest rendered turn
    // is not the end of the session; comparing it against session-end activity
    // would falsely claim that later turns were non-turn trailing records.
    if transcript
        .truncation
        .range
        .as_ref()
        .is_some_and(|range| range.omitted_after > 0)
    {
        return;
    }
    let newest_turn = transcript.turns.iter().rev().find_map(|turn| turn.ts);
    let activity_after_newest_turn = transcript
        .session
        .last_activity_at
        .as_ref()
        .zip(newest_turn.as_ref())
        .is_some_and(|(activity, newest_turn)| activity.timestamp() > newest_turn.timestamp());
    let Some(trailing_record) = transcript.trailing_record.as_ref() else {
        if activity_after_newest_turn {
            if let Some(newest_turn) = newest_turn {
                out.push_str(&format!(
                    "Note: The store records activity at {}, after the newest turn rendered here ({}). \
                     What came later is a record `show` does not render as a turn.\n",
                    human_timestamp(transcript.session.last_activity_at.expect("activity was checked")),
                    human_timestamp(newest_turn)
                ));
            }
        }
        return;
    };

    let label = match trailing_record.timestamp {
        Some(timestamp) => format!(
            "`{}` at {}",
            trailing_record.kind,
            human_timestamp(timestamp)
        ),
        None => format!("`{}` (timestamp unavailable)", trailing_record.kind),
    };
    if let Some(newest_turn) = newest_turn {
        if activity_after_newest_turn {
            out.push_str(&format!(
                "Note: The store records activity at {}, after the newest turn rendered here ({}). \
                 The newest trailing record is {label}; `show` does not render it as a turn.\n",
                human_timestamp(transcript.session.last_activity_at.expect("activity was checked")),
                human_timestamp(newest_turn)
            ));
            return;
        }
    }
    out.push_str(&format!(
        "Note: The newest trailing record is {label}; `show` does not render it as a turn.\n"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_tapes_core::model::{
        End, OrdinalRange, Role, SourceDescriptor, TrailingRecord, Turn, TurnKind, TurnRange,
        TurnWindow,
    };
    use chrono::{DateTime, Utc};

    fn transcript(truncated: bool) -> Transcript {
        Transcript {
            session: Session {
                id: "s1".to_owned(),
                source: SourceDescriptor::installed("claude", "fixture-recording"),
                metadata: None,
                model: None,
                model_observation: None,
                model_selections: Vec::new(),
                launch: None,
                title: None,
                derived_title: None,
                derived_title_truncated: None,
                directory: None,
                started_at: Some(Utc::now()),
                last_activity_at: Some(Utc::now()),
                live: None,
                cost: None,
                tokens: None,
                accounting: None,
                start_uncertain: false,
                occurrence: None,
                usage_detail: None,
                list_price_estimate: None,
                t3: None,
            },
            turns: vec![Turn {
                origin: None,
                text_truncated: None,
                text_chars: None,
                context_event: None,
                model: None,
                role: Role::User,
                kind: TurnKind::Operator,
                text: "fix the parser".to_owned(),
                ts: None,
                ordinal: 0,
                native_id: None,
                request_turn_id: None,
                metadata: None,
                record_ref: None,
                parts: Vec::new(),
                coverage: None,
                channel: None,
                recipient: None,
                tool: None,
            }],
            truncated,
            truncation: Truncation {
                window: truncated.then_some(TurnWindow {
                    returned: 1,
                    omitted: 2,
                    omitted_from: End::Head,
                    bound: 1,
                    ordinals: Some(OrdinalRange { first: 2, last: 2 }),
                    omitted_exact: true,
                }),
                range: None,
                source: Vec::new(),
            },
            read: None,
            terminal: None,
            text_tail: None,
            artifacts: Vec::new(),
            graph: None,
            trailing_record: None,
            notes: vec!["Skipped 1 unparseable line.".to_owned()],
            projection: None,
            kinds: None,
            locations: None,
        }
    }

    #[test]
    fn the_human_render_says_when_it_is_a_window() {
        let windowed = render_transcript(&transcript(true), false, None);
        assert!(
            windowed.contains(
                "Showing the last 1 of 3 turns; 2 earlier turns fall outside the 1-turn window"
            ),
            "{windowed}"
        );
        assert!(windowed.contains("--tail 3"), "{windowed}");
        assert!(windowed.contains("tapes export"), "{windowed}");
        assert!(windowed.contains("Skipped 1 unparseable line."));

        let whole = render_transcript(&transcript(false), false, None);
        assert!(!whole.contains("Showing the last"), "{whole}");
        assert!(whole.contains("Skipped 1 unparseable line."));
        let mut lines = whole.lines();
        assert_eq!(lines.next(), Some("# claude s1"), "{whole}");
        assert!(
            lines
                .next()
                .is_some_and(|line| line.starts_with("# turns: 1 (#0)")),
            "{whole}"
        );
        assert!(whole.contains("\n[user #0]\nfix the parser\n"), "{whole}");
        assert!(
            whole
                .lines()
                .last()
                .is_some_and(|line| line.starts_with("# turns: 1 (#0)")),
            "{whole}"
        );
    }

    #[test]
    fn an_uncertain_start_is_named_as_a_floor() {
        let mut floor = transcript(false);
        floor.session.start_uncertain = true;
        let rendered = render_transcript(&floor, false, None);
        assert!(
            rendered.contains("The recorded start could not be read"),
            "{rendered}"
        );
        assert!(!render_transcript(&transcript(false), false, None).contains("could not be read"));
    }

    /// A source bound is the reader's own limit, so its note names what was
    /// read and does not offer a wider window as the remedy.
    #[test]
    fn a_source_bound_is_named_without_offering_a_window_as_the_remedy() {
        let mut bounded = transcript(false);
        bounded.truncated = true;
        bounded.truncation.source = vec![
            SourceBound::FileTail {
                bytes: 4 * 1024 * 1024,
            },
            SourceBound::RecordPage {
                records: 1000,
                of: "messages".to_owned(),
            },
            SourceBound::TurnText {
                turns: 1,
                chars: 4000,
            },
        ];
        let rendered = render_transcript(&bounded, false, None);
        assert!(
            rendered.contains("Only the final 4 MiB of the recording was read"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Only the newest 1000 messages were fetched from the store"),
            "{rendered}"
        );
        assert!(
            rendered.contains("1 turn carries text cut at 4000 characters"),
            "{rendered}"
        );
        assert!(!rendered.contains("Use --tail"), "{rendered}");
    }

    /// `list` reads activity from the newest record in the store, `show`
    /// renders only turns, and a session whose last record is harness state
    /// leaves the two disagreeing. The render says so rather than leaving a
    /// reader to open the raw store.
    #[test]
    fn a_stamp_past_the_newest_rendered_turn_is_named() {
        let newest_turn = "2026-08-23T23:24:52Z".parse::<DateTime<Utc>>().unwrap();
        let mut session = transcript(false);
        session.turns[0].ts = Some(newest_turn);
        session.session.last_activity_at = Some("2026-08-23T23:27:56Z".parse().unwrap());
        let rendered = render_transcript(&session, false, None);
        assert!(rendered.contains("does not render as a turn"), "{rendered}");
        assert!(rendered.contains("23:27:56"), "{rendered}");
        assert!(rendered.contains("23:24:52"), "{rendered}");

        session.session.last_activity_at = Some(newest_turn);
        let agreeing = render_transcript(&session, false, None);
        assert!(
            !agreeing.contains("does not render as a turn"),
            "{agreeing}"
        );
    }

    #[test]
    fn subsecond_activity_in_the_same_rendered_second_is_not_named() {
        let newest_turn = "2026-08-23T23:24:52Z".parse::<DateTime<Utc>>().unwrap();
        let mut transcript = transcript(false);
        transcript.turns[0].ts = Some(newest_turn);
        transcript.session.last_activity_at =
            Some("2026-08-23T23:24:52.400Z".parse::<DateTime<Utc>>().unwrap());

        let same_second = render_transcript(&transcript, false, None);
        assert!(
            !same_second.contains("The store records activity"),
            "{same_second}"
        );

        transcript.session.last_activity_at =
            Some("2026-08-23T23:24:53Z".parse::<DateTime<Utc>>().unwrap());
        let next_second = render_transcript(&transcript, false, None);
        assert!(
            next_second.contains("The store records activity"),
            "{next_second}"
        );
    }

    #[test]
    fn a_verified_trailing_record_names_its_kind_and_timestamp() {
        let newest_turn = "2026-08-23T23:24:52Z".parse::<DateTime<Utc>>().unwrap();
        let trailing_timestamp = "2026-08-23T23:27:56Z".parse::<DateTime<Utc>>().unwrap();
        let mut transcript = transcript(false);
        transcript.turns[0].ts = Some(newest_turn);
        transcript.session.last_activity_at = Some(trailing_timestamp);
        transcript.trailing_record = Some(TrailingRecord {
            kind: "event_msg".to_owned(),
            timestamp: Some(trailing_timestamp),
        });

        let rendered = render_transcript(&transcript, false, None);
        assert!(
            rendered.contains("The newest trailing record is `event_msg` at 2026-08-23T23:27:56Z"),
            "{rendered}"
        );
    }

    /// A caller that did not name a session is told which one it got and how
    /// to step past it, since the newest session in a project is usually the
    /// caller itself.
    #[test]
    fn latest_names_the_session_it_picked_and_how_to_skip_it() {
        let picked = render_transcript(&transcript(false), true, None);
        assert!(picked.starts_with("# claude s1"), "{picked}");
        assert!(picked.contains("--exclude s1"), "{picked}");

        let named = render_transcript(&transcript(false), false, None);
        assert!(!named.contains("--exclude"), "{named}");
    }

    #[test]
    fn show_summary_lines_surface_range_and_gap_reasons_at_top_and_bottom() {
        let mut ranged = transcript(false);
        ranged.turns[0].ordinal = 2;
        ranged.turns[0].ts = Some("2026-08-23T23:24:52Z".parse().unwrap());
        ranged.session.last_activity_at = Some("2026-08-23T23:59:59Z".parse().unwrap());
        ranged.truncated = true;
        ranged.truncation.range = Some(TurnRange {
            first: 2,
            last: Some(2),
            omitted_before: 2,
            omitted_after: 3,
        });
        let rendered = render_transcript(&ranged, false, None);
        let top = rendered.lines().nth(1).unwrap();
        let bottom = rendered.lines().last().unwrap();
        assert!(
            top.starts_with("# turns: 1 (#2; 2 earlier, 3 later omitted)"),
            "{top}"
        );
        assert!(
            bottom.starts_with("# turns: 1 (#2; 2 earlier, 3 later omitted)"),
            "{bottom}"
        );
        assert!(rendered.contains("Showing --turns 2..2"), "{rendered}");
        assert!(
            !rendered.contains("does not render as a turn"),
            "omitted_after > 0 should not trigger trailing-activity false alarm:\n{rendered}"
        );

        let mut cos_like = transcript(false);
        cos_like.truncated = true;
        cos_like.truncation.source = vec![SourceBound::InputCoverage { gaps: 1 }];
        cos_like.read = Some(
            serde_json::from_value(serde_json::json!({
                "source_length": 100,
                "configured_bound": 1024,
                "coordinate_domain": "cos-session-virtual-file-bytes",
                "producer": "chat-on-steroids",
                "projection": agent_tapes_core::model::SESSION_SCHEMA,
                "projection_options": ["format=cos"],
                "observed_at": Utc::now(),
                "ranges": [],
                "gaps": [{
                    "span": {"start": 0, "end": 0},
                    "reason": "cos-observation-only: history not observed by COS is unknown"
                }]
            }))
            .unwrap(),
        );
        let rendered = render_transcript(&cos_like, false, None);
        let top = rendered.lines().nth(1).unwrap();
        let bottom = rendered.lines().last().unwrap();
        assert!(
            top.contains("1 coverage gap (cos-observation-only)"),
            "{top}"
        );
        assert!(
            bottom.contains("1 coverage gap (cos-observation-only)"),
            "{bottom}"
        );
        assert_eq!(
            rendered.matches("explicit coverage gap").count(),
            1,
            "{rendered}"
        );
        assert!(
            rendered.contains("cos-observation-only: history not observed by COS is unknown"),
            "{rendered}"
        );
    }
}
