//! Handlers and streaming sinks for `show`, `events`, and `timeline`.

use agent_tapes_core::backend::Backend;
use agent_tapes_core::event::EventRecord;
use agent_tapes_core::model::{
    human_bytes, Projection, ReadEvidence, Session, SourceBound, Truncation, Turn, TurnRange,
    TurnSelection,
};
use agent_tapes_core::EventSink;
use anyhow::{anyhow, Result};

use crate::cli::{
    refuse_full_supplied, PriceArgs, ReadArgs, SelectionArgs, SessionQueryArgs, TailArg,
    TurnKindArgs, TurnsRangeArg,
};
use crate::remote_cli::{remote_show, remote_show_args};
use crate::render::transcript::{
    append_origin_person_note, count_footer_notes, print_events, print_transcript, render_event,
    render_footer, render_header, render_latest_note, render_notes, render_show_header,
    render_show_summary_line, render_truncation_notes, render_turn, summarize_gap_tags,
};
use crate::render::{print_availability_note, print_json, print_selection_warnings};
use crate::{liveness, misuse};

#[allow(clippy::too_many_arguments)]
pub(crate) fn show(
    turn_chars: Option<usize>,
    selection: SelectionArgs,
    read: ReadArgs,
    tail: Option<TailArg>,
    turn_range: Option<TurnsRangeArg>,
    exchange: bool,
    kinds: TurnKindArgs,
    full: bool,
    json: bool,
    prices: PriceArgs,
    remote: Option<String>,
) -> Result<()> {
    selection.validate_input()?;
    read.refuse_supplied(&selection.input)?;
    let by_latest = selection.latest;
    let turns = if exchange {
        Some((
            kinds.origin.map_or(TurnSelection::EXCHANGE, |origin| {
                TurnSelection::EXCHANGE.with_origin(origin)
            }),
            "--exchange",
        ))
    } else {
        kinds.selection()
    };
    if remote.is_some() && selection.input.native() {
        return Err(misuse("--native-store conflicts with --remote"));
    }
    if remote.is_some() && prices.prices.is_some() {
        return Err(misuse(
            "--prices prices a local read; a replica's answer under --remote is not priced",
        ));
    }
    if let Some(destination) = remote.as_deref() {
        let args = remote_show_args(
            &selection, &read, tail, turn_range, exchange, &kinds, full, turn_chars,
        );
        let mut transcript = remote_show(destination, &args)?;
        transcript.session.source.replica = Some(destination.to_owned());
        if json {
            print_json(&transcript, &selection.input)?;
        } else {
            print_transcript(&transcript, by_latest, turns.map(|(_, flag)| flag));
        }
        return Ok(());
    }
    let installed_backends = (!selection.input.supplied())
        .then(|| read.backends(&selection.input))
        .transpose()?;
    let latest_warnings = installed_backends.as_deref().map_or_else(
        || Ok(Vec::new()),
        |backends| selection.latest_warnings(backends),
    )?;
    print_selection_warnings(&latest_warnings);
    let explicit_tail = tail.and_then(TailArg::count);
    let tail_is_all = matches!(tail, Some(TailArg::All));
    if !selection.input.supplied() && (full || turn_range.is_some()) {
        return show_full(
            &selection,
            explicit_tail,
            turn_range,
            turns,
            json,
            by_latest,
            turn_chars,
            prices.table()?,
        );
    }
    let effective_tail = match tail {
        Some(TailArg::Count(count)) => Some(count),
        Some(TailArg::All) => None,
        None if full || turn_range.is_some() => None,
        None => Some(100),
    };
    let mut transcript = if selection.input.supplied() {
        let backends = selection.input.backends()?;
        // Supplied inputs read every parsed turn before slicing,
        // kind-filtering, and checking `--output-bytes`, so narrow
        // `--turns`/`--exchange`/`--turn-chars` requests succeed even
        // when the full unfiltered session exceeds `--output-bytes`.
        let read_tail = if turn_range.is_some() || turns.is_some() || full || tail_is_all {
            usize::MAX
        } else {
            effective_tail.unwrap_or(usize::MAX)
        };
        agent_tapes_core::show_unbudgeted_with_backends(
            &backends,
            selection.selection(),
            read_tail,
        )?
    } else {
        // A selection or `--tail all` takes every turn the bounded read
        // reached so kind filtering counts kept turns rather than raw turns.
        let read_tail = if turns.is_some() || tail_is_all {
            usize::MAX
        } else {
            effective_tail.unwrap_or(usize::MAX)
        };
        let mut transcript = agent_tapes_core::show_with_backends(
            installed_backends
                .as_deref()
                .expect("installed backends are present for an installed selection"),
            selection.selection(),
            read_tail,
        )?;
        liveness::annotate(std::slice::from_mut(&mut transcript.session));
        transcript
    };
    if let Some(range) = turn_range {
        transcript.slice_ordinals(range.first, range.last);
    }
    let mut transcript = match turns {
        Some((kept, _)) => transcript.project(kept, effective_tail.unwrap_or(usize::MAX)),
        None => {
            if turn_range.is_some() {
                if let Some(bound) = effective_tail {
                    transcript.apply_tail(bound);
                }
            }
            transcript
        }
    };
    if let Some(limit) = turn_chars {
        for turn in &mut transcript.turns {
            turn.cap_text(limit);
        }
    }
    if selection.input.supplied() {
        agent_tapes_core::input::check_output_bytes(
            &transcript,
            selection.input.output_bytes.get(),
        )?;
    }
    if let Some(table) = prices.table()? {
        transcript.session.price(&table);
    }
    append_origin_person_note(
        &mut transcript,
        !selection.input.supplied() && !selection.input.native(),
        selection.resolved_t3.as_ref(),
    );
    if json {
        print_json(&transcript, &selection.input)?;
    } else {
        print_transcript(&transcript, by_latest, turns.map(|(_, flag)| flag));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn events(
    selection: SessionQueryArgs,
    read: ReadArgs,
    tail: Option<usize>,
    name: Vec<String>,
    command: Option<String>,
    count: bool,
    call_id: Vec<String>,
    program: Vec<String>,
    full: bool,
    json: bool,
    full_arguments: bool,
) -> Result<()> {
    selection.validate_input()?;
    if selection.input.after_occurrence.is_some() {
        return Err(anyhow!("--after-occurrence is not supported by events"));
    }
    read.refuse_supplied(&selection.input)?;
    if full {
        refuse_full_supplied(&selection.input)?;
    }
    selection.validate_window()?;
    if selection.single().is_none() && !selection.has_set_selection() {
        return Err(anyhow!(
            "events needs a session ID, --latest, or an explicit selection such as --here"
        ));
    }
    let by_latest = selection.latest;
    let options = agent_tapes_core::event::EventOptions { full_arguments };
    let event_backends = if selection.input.supplied() || full {
        selection.input.backends()?
    } else {
        read.backends(&selection.input)?
    };
    let latest_warnings = if selection.input.supplied() {
        Vec::new()
    } else {
        selection.latest_warnings(&event_backends)?
    };
    print_selection_warnings(&latest_warnings);
    let filter = agent_tapes_core::event::EventFilter {
        names: &name,
        call_ids: &call_id,
        programs: &program,
        command: command.as_deref(),
    };
    if selection.single().is_none() || count {
        return events_selection(
            &selection,
            &event_backends,
            tail,
            &filter,
            options,
            full,
            count,
            json,
        );
    }
    if full {
        return events_full(&selection, tail, &filter, json, by_latest, options);
    }
    let mut events = agent_tapes_core::events_with_options_with_backends(
        &event_backends,
        selection.single().expect("single selection"),
        tail.unwrap_or(usize::MAX),
        options,
    )?;
    if !selection.input.supplied() {
        liveness::annotate(std::slice::from_mut(&mut events.session));
    }
    events.retain(&filter);
    if json {
        print_json(&events, &selection.input)?;
    } else {
        print_events(&events, by_latest);
    }
    Ok(())
}

pub(crate) fn timeline(
    query: SessionQueryArgs,
    read: ReadArgs,
    full: bool,
    sizes: bool,
    json: bool,
) -> Result<()> {
    query.validate_input()?;
    read.refuse_supplied(&query.input)?;
    let backends = if query.input.supplied() || full {
        query.input.backends()?
    } else {
        read.backends(&query.input)?
    };
    let warnings = query.latest_warnings(&backends)?;
    print_selection_warnings(&warnings);
    let mut sink = TimelineOutput {
        out: std::io::stdout().lock(),
        json,
        sizes,
        first_session: true,
        first_record: true,
        current_session: None,
    };
    if json {
        use std::io::Write;
        write!(
            sink.out,
            "{{\"schema\":\"{}\",\"sessions\":[",
            agent_tapes_core::timeline::SCHEMA
        )?;
    }
    if let Some(one) = query.single() {
        agent_tapes_core::timeline::single(&backends, one, full, sizes, &mut sink)?;
    } else {
        if !query.has_set_selection() {
            return Err(misuse(
                "timeline needs a session ID, --latest, or an explicit selection such as --here",
            ));
        }
        agent_tapes_core::timeline::selection(&backends, &query.set(), full, sizes, &mut sink)?;
    }
    if json {
        use std::io::Write;
        writeln!(sink.out, "]}}")?;
    }
    Ok(())
}

/// `show --full` (and `show --turns` on installed stores) writes each turn as
/// the reader produces it, so the whole recording is never held. `--tail` keeps
/// only a ring of the newest turns.
#[allow(clippy::too_many_arguments)]
fn show_full(
    selection: &SelectionArgs,
    tail: Option<usize>,
    range: Option<TurnsRangeArg>,
    turns: Option<(TurnSelection, &'static str)>,
    json: bool,
    by_latest: bool,
    turn_chars: Option<usize>,
    prices: Option<agent_tapes_core::pricing::PriceTable>,
) -> Result<()> {
    let stdout = std::io::stdout();
    let mut sink = FullShow {
        turn_chars,
        prices,
        out: std::io::BufWriter::new(stdout.lock()),
        by_latest,
        tail,
        range,
        projection: turns.map(|(kept, flag)| (Projection::new(kept), flag)),
        installed: !selection.input.supplied() && !selection.input.native(),
        resolved_t3: selection.resolved_t3.clone(),
        json,
        writer: None,
        session: None,
        window: std::collections::VecDeque::new(),
        last: None,
        total: 0,
        omitted_before: 0,
        omitted_after: 0,
        emitted: 0,
        first_ordinal: None,
        last_ordinal: None,
    };
    let read = agent_tapes_core::show_full_with_backends(
        &selection.input.backends()?,
        selection.selection(),
        &mut sink,
    )?;
    sink.finish(read)
}

#[allow(clippy::too_many_arguments)]
fn events_selection(
    query: &SessionQueryArgs,
    backends: &[Box<dyn Backend>],
    tail: Option<usize>,
    filter: &agent_tapes_core::event::EventFilter<'_>,
    options: agent_tapes_core::event::EventOptions,
    full: bool,
    count_only: bool,
    json: bool,
) -> Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    if json {
        write!(
            out,
            "{{\"schema\":\"tapes-events-selection/4\",\"sessions\":["
        )?;
    }
    let mut first = true;
    let mut emit = |backend: &dyn Backend, session: &Session| -> Result<()> {
        if json {
            if !first {
                write!(out, ",")?;
            }
            write!(out, "{{")?;
        }
        first = false;
        let mut sink = SelectionEvents {
            out: &mut out,
            count: 0,
            json,
            count_only,
            writer: None,
        };
        let events = if full {
            agent_tapes_core::events_full_for_session(
                backend,
                session,
                tail.unwrap_or(usize::MAX),
                filter,
                options,
                &mut sink,
            )?
            .events
        } else {
            let mut events =
                backend.events_with_options(session, tail.unwrap_or(usize::MAX), options)?;
            events.retain(filter);
            sink.session(&events.session)?;
            for record in &events.events {
                sink.record(record.clone())?;
            }
            events
        };
        let calls = sink.count;
        if let Some(writer) = sink.writer.take() {
            writer.close(sink.out, &events)?;
        }
        if json {
            if !count_only {
                write!(sink.out, ",")?;
            }
            write!(
                sink.out,
                "\"session\":{},\"count\":{},\"partial\":{},\"truncation\":{}}}",
                serde_json::to_string(&events.session)?,
                calls,
                events.truncated,
                serde_json::to_string(&events.truncation)?
            )?;
        } else {
            writeln!(
                sink.out,
                "{} ({}): {} calls; partial={}",
                events.session.id,
                events.session.harness(),
                calls,
                events.truncated
            )?;
            let mut notes = String::new();
            render_truncation_notes(&mut notes, &events.truncation);
            sink.out.write_all(notes.as_bytes())?;
        }
        Ok(())
    };
    if let Some(one) = query.single() {
        agent_tapes_core::visit_event_session(backends, one, &mut emit)?;
    } else {
        let discovery = agent_tapes_core::visit_event_sessions(backends, &query.set(), &mut emit)?;
        if json {
            writeln!(
                out,
                "],\"discovery\":{}}}",
                serde_json::to_string(&discovery)?
            )?;
            out.flush()?;
            return Ok(());
        }
        out.flush()?;
        drop(out);
        print_availability_note(&discovery);
        return Ok(());
    }
    if json {
        writeln!(out, "]}}")?;
    }
    out.flush()?;
    Ok(())
}

struct SelectionEvents<'a, W: std::io::Write> {
    out: &'a mut W,
    count: usize,
    json: bool,
    count_only: bool,
    writer: Option<agent_tapes_core::event::StreamedEventsJson>,
}
impl<W: std::io::Write> agent_tapes_core::EventSink for SelectionEvents<'_, W> {
    fn session(&mut self, session: &Session) -> Result<()> {
        if !self.count_only {
            if self.json {
                self.out.write_all(b"\"events\":")?;
                self.writer = Some(agent_tapes_core::event::StreamedEventsJson::open(
                    self.out, session,
                )?);
            } else {
                self.out
                    .write_all(render_header(session, false).as_bytes())?;
            }
        }
        Ok(())
    }
    fn record(&mut self, record: EventRecord) -> Result<()> {
        if record.event.kind == agent_tapes_core::event::EventKind::ToolCall {
            self.count += 1;
        }
        if !self.count_only {
            if let Some(writer) = &mut self.writer {
                writer.record(self.out, &record)?;
            } else {
                self.out.write_all(render_event(&record).as_bytes())?;
                self.out.write_all(b"\n")?;
            }
        }
        Ok(())
    }
}

/// `events --full` writes each kept event as the second read pairs it, so the
/// whole recording is never held.
fn events_full(
    selection: &SessionQueryArgs,
    tail: Option<usize>,
    filter: &agent_tapes_core::event::EventFilter<'_>,
    json: bool,
    by_latest: bool,
    options: agent_tapes_core::event::EventOptions,
) -> Result<()> {
    let stdout = std::io::stdout();
    let mut sink = FullEvents {
        out: std::io::BufWriter::new(stdout.lock()),
        by_latest,
        json,
        writer: None,
    };
    let streamed = agent_tapes_core::events_full_with_options_with_backends(
        &selection.input.backends()?,
        selection.single().expect("single selection"),
        tail.unwrap_or(usize::MAX),
        filter,
        options,
        &mut sink,
    )?;
    sink.finish(streamed)
}

struct FullEvents<W: std::io::Write> {
    out: W,
    by_latest: bool,
    json: bool,
    /// The events object being written, under `--json`.
    writer: Option<agent_tapes_core::event::StreamedEventsJson>,
}

impl<W: std::io::Write> agent_tapes_core::EventSink for FullEvents<W> {
    fn session(&mut self, session: &Session) -> Result<()> {
        let mut session = session.clone();
        liveness::annotate(std::slice::from_mut(&mut session));
        if self.json {
            self.writer = Some(agent_tapes_core::event::StreamedEventsJson::open(
                &mut self.out,
                &session,
            )?);
        } else {
            self.out
                .write_all(render_header(&session, self.by_latest).as_bytes())?;
        }
        Ok(())
    }

    fn record(&mut self, record: EventRecord) -> Result<()> {
        match &mut self.writer {
            Some(writer) => writer.record(&mut self.out, &record)?,
            None => {
                self.out.write_all(render_event(&record).as_bytes())?;
                self.out.write_all(b"\n")?;
            }
        }
        Ok(())
    }
}

impl<W: std::io::Write> FullEvents<W> {
    fn finish(mut self, streamed: agent_tapes_core::StreamedEvents) -> Result<()> {
        let events = &streamed.events;
        if let Some(writer) = self.writer.take() {
            writer.close(&mut self.out, events)?;
            self.out.write_all(b"\n")?;
            self.out.flush()?;
            return Ok(());
        }
        let mut footer = String::new();
        if self.by_latest {
            render_latest_note(&mut footer, &events.session);
        }
        render_truncation_notes(&mut footer, &events.truncation);
        render_notes(&mut footer, &events.notes);
        footer.push_str(&format!(
            "Read evidence: the whole recording was streamed twice; {}.\n",
            streamed
                .read
                .coordinates
                .describe(streamed.read.source_length)
        ));
        self.out.write_all(footer.as_bytes())?;
        self.out.flush()?;
        Ok(())
    }
}

struct FullShow<W: std::io::Write> {
    turn_chars: Option<usize>,
    /// The table the session is priced with, where one is in effect.
    prices: Option<agent_tapes_core::pricing::PriceTable>,
    out: W,
    by_latest: bool,
    tail: Option<usize>,
    range: Option<TurnsRangeArg>,
    /// The kinds kept, counting what they omit, and the flag that chose them.
    projection: Option<(Projection, &'static str)>,
    installed: bool,
    resolved_t3: Option<agent_tapes_core::model::T3Thread>,
    json: bool,
    /// The session object being written, under `--json`.
    writer: Option<agent_tapes_core::model::StreamedSessionJson>,
    session: Option<Session>,
    /// The newest turns, under `--tail`.
    window: std::collections::VecDeque<Turn>,
    /// The newest turn written, which the activity note compares against.
    last: Option<Turn>,
    total: usize,
    omitted_before: usize,
    omitted_after: usize,
    emitted: usize,
    first_ordinal: Option<usize>,
    last_ordinal: Option<usize>,
}

impl<W: std::io::Write> agent_tapes_core::TurnSink for FullShow<W> {
    fn session(&mut self, session: &Session) -> Result<()> {
        let mut session = session.clone();
        liveness::annotate(std::slice::from_mut(&mut session));
        if let Some(table) = &self.prices {
            session.price(table);
        }
        if self.json {
            self.writer = Some(agent_tapes_core::model::StreamedSessionJson::open(
                &mut self.out,
                &session,
            )?);
        } else if self.tail.is_none() {
            self.out
                .write_all(render_show_header(&session).as_bytes())?;
            let notice = match self.range {
                Some(range) => format!(
                    "# streaming turns {} from whole recording; counts and notes appear at the end\n",
                    range.to_cli_value()
                ),
                None => "# streaming whole recording; counts and notes appear at the end\n"
                    .to_owned(),
            };
            self.out.write_all(notice.as_bytes())?;
        }
        self.session = Some(session);
        Ok(())
    }

    fn turn(&mut self, mut turn: Turn) -> Result<()> {
        if let Some(range) = self.range {
            if turn.ordinal < range.first {
                self.omitted_before += 1;
                return Ok(());
            }
            if range.last.is_some_and(|last| turn.ordinal > last) {
                self.omitted_after += 1;
                return Ok(());
            }
        }
        if let Some((projection, _)) = &mut self.projection {
            if !projection.admit_turn(&turn) {
                return Ok(());
            }
        }
        if let Some(limit) = self.turn_chars {
            turn.cap_text(limit);
        }
        self.total += 1;
        match self.tail {
            Some(0) => {}
            Some(bound) => {
                if self.window.len() == bound {
                    self.window.pop_front();
                }
                self.window.push_back(turn);
            }
            None => {
                self.emit(&turn)?;
                if self.first_ordinal.is_none() {
                    self.first_ordinal = Some(turn.ordinal);
                }
                self.last_ordinal = Some(turn.ordinal);
                self.emitted += 1;
                self.last = Some(turn);
            }
        }
        Ok(())
    }
}

impl<W: std::io::Write> FullShow<W> {
    fn emit(&mut self, turn: &Turn) -> Result<()> {
        match &mut self.writer {
            Some(writer) => writer.turn(&mut self.out, turn)?,
            None => self.out.write_all(render_turn(turn).as_bytes())?,
        }
        Ok(())
    }

    fn finish(mut self, read: agent_tapes_core::backend::StreamedTranscript) -> Result<()> {
        let session = self
            .session
            .take()
            .ok_or_else(|| anyhow!("the whole-recording read resolved no session"))?;
        let buffered_tail = self.tail.is_some();
        let (turns, window, shown_count, first_ord, last_ord) = match self.tail {
            Some(bound) => {
                let turns = self.window.drain(..).collect::<Vec<_>>();
                let count = turns.len();
                let first = turns.first().map(|turn| turn.ordinal);
                let last = turns.last().map(|turn| turn.ordinal);
                let window = Truncation::window_of(&turns, self.total, bound);
                (turns, window, count, first, last)
            }
            None => (
                self.last.take().into_iter().collect(),
                None,
                self.emitted,
                self.first_ordinal,
                self.last_ordinal,
            ),
        };
        let mut transcript = read.transcript(session, turns, window);
        if let Some(range) = self.range {
            if self.omitted_before > 0 || self.omitted_after > 0 {
                transcript.truncation.range = Some(TurnRange {
                    first: range.first,
                    last: range.last,
                    omitted_before: self.omitted_before,
                    omitted_after: self.omitted_after,
                });
                transcript.truncated = !transcript.truncation.is_empty();
            }
        }
        let flag = self.projection.take().map(|(projection, flag)| {
            transcript.projection = Some(projection);
            flag
        });
        append_origin_person_note(&mut transcript, self.installed, self.resolved_t3.as_ref());
        if let Some(mut writer) = self.writer.take() {
            if buffered_tail {
                for turn in &transcript.turns {
                    writer.turn(&mut self.out, turn)?;
                }
            }
            writer.close(&mut self.out, &transcript)?;
            self.out.write_all(b"\n")?;
            self.out.flush()?;
            return Ok(());
        }
        let mut footer = String::new();
        render_footer(&mut footer, &transcript, self.by_latest, flag);
        footer.push_str(&format!(
            "Read evidence: the whole recording was streamed; {}.\n",
            read.coordinates.describe(read.source_length)
        ));
        let note_count = count_footer_notes(&footer);
        let top_summary = render_show_summary_line(
            &transcript,
            shown_count,
            first_ord,
            last_ord,
            true,
            Some(note_count),
        );
        let bottom_summary =
            render_show_summary_line(&transcript, shown_count, first_ord, last_ord, true, None);
        if buffered_tail {
            self.out
                .write_all(render_show_header(&transcript.session).as_bytes())?;
            self.out.write_all(top_summary.as_bytes())?;
            for turn in &transcript.turns {
                self.out.write_all(render_turn(turn).as_bytes())?;
            }
        }
        self.out.write_all(footer.as_bytes())?;
        self.out.write_all(bottom_summary.as_bytes())?;
        self.out.flush()?;
        Ok(())
    }
}

struct TimelineOutput<W: std::io::Write> {
    out: W,
    json: bool,
    sizes: bool,
    first_session: bool,
    first_record: bool,
    current_session: Option<(String, String)>,
}

fn describe_timeline_partial(truncation: &Truncation, read: Option<&ReadEvidence>) -> String {
    let mut parts = Vec::new();
    let mut shifts_ordinals = false;
    for bound in &truncation.source {
        match bound {
            SourceBound::FileTail { bytes } => {
                shifts_ordinals = true;
                parts.push(format!("final {} read", human_bytes(*bytes)));
            }
            SourceBound::RecordPage { records, of } => {
                shifts_ordinals = true;
                parts.push(format!("newest {records} {of} fetched"));
            }
            SourceBound::TurnText { turns, chars } => {
                let noun = if *turns == 1 { "turn" } else { "turns" };
                parts.push(format!("text cut at {chars} chars on {turns} {noun}"));
            }
            SourceBound::InputCoverage { gaps } => {
                let noun = if *gaps == 1 { "gap" } else { "gaps" };
                let tags = summarize_gap_tags(read);
                if tags.is_empty() {
                    parts.push(format!("{gaps} coverage {noun}"));
                } else {
                    parts.push(format!("{gaps} coverage {noun} ({tags})"));
                }
            }
        }
    }
    if shifts_ordinals {
        parts.push(
            "ordinals start at 0 from the read window; pass --full for whole-recording ordinals"
                .to_owned(),
        );
    }
    parts.join("; ")
}

impl<W: std::io::Write> agent_tapes_core::timeline::Sink for TimelineOutput<W> {
    fn session(
        &mut self,
        session: &agent_tapes_core::model::Session,
        truncation: Option<&Truncation>,
        read: Option<&ReadEvidence>,
    ) -> Result<()> {
        self.current_session = Some((session.harness().to_owned(), session.id.clone()));
        if self.json {
            if !self.first_session {
                write!(self.out, ",")?;
            }
            self.first_session = false;
            write!(self.out, "{{\"session\":")?;
            serde_json::to_writer(&mut self.out, &session.id)?;
            write!(self.out, ",\"records\":[")?;
        } else if let Some(truncation) = truncation {
            let summary = describe_timeline_partial(truncation, read);
            if !summary.is_empty() {
                writeln!(
                    self.out,
                    "# {} {} | partial: {summary}",
                    session.harness(),
                    session.id
                )?;
            }
        }
        self.first_record = true;
        Ok(())
    }
    fn record(&mut self, record: agent_tapes_core::timeline::Record) -> Result<()> {
        if self.json {
            if !self.first_record {
                write!(self.out, ",")?;
            }
            serde_json::to_writer(&mut self.out, &record)?;
        } else {
            let ts = record
                .ts
                .map(|ts| ts.to_rfc3339())
                .unwrap_or_else(|| "-".into());
            write!(self.out, "{} {} {ts}", record.ordinal, record.kind.label())?;
            if self.sizes {
                if let Some(chars) = record.chars {
                    write!(self.out, " {chars} chars")?;
                }
                if let Some(tool) = &record.tool {
                    write!(self.out, " tool={tool}")?;
                }
                if !record.artifacts.is_empty() {
                    write!(self.out, " [{}]", record.artifacts.join(", "))?;
                }
            }
            writeln!(self.out)?;
        }
        self.first_record = false;
        Ok(())
    }
    fn end(
        &mut self,
        truncated: bool,
        truncation: &Truncation,
        read: Option<&ReadEvidence>,
        notes: &[String],
    ) -> Result<()> {
        if self.json {
            write!(self.out, "],\"truncated\":{truncated}")?;
            if !truncation.is_empty() {
                write!(self.out, ",\"truncation\":")?;
                serde_json::to_writer(&mut self.out, truncation)?;
            }
            write!(self.out, ",\"notes\":")?;
            serde_json::to_writer(&mut self.out, notes)?;
            write!(self.out, "}}")?;
        } else if truncated || !notes.is_empty() {
            if let Some((harness, id)) = &self.current_session {
                let summary = describe_timeline_partial(truncation, read);
                if !summary.is_empty() {
                    writeln!(self.out, "# {harness} {id} | partial: {summary}")?;
                }
            }
            for note in notes {
                writeln!(self.out, "# note: {note}")?;
            }
        }
        Ok(())
    }
}
