//! Handlers for `read`, `page`, `history-search`, `metadata`, `child`,
//! `lineage`, `brief`, `workset`, and `locate`.

use std::path::PathBuf;

use agent_tapes_core::byte_size::ByteSize;
use agent_tapes_core::model::{human_speaker, human_timestamp};
use anyhow::{anyhow, Result};

use crate::cli::{
    antigravity_native_store, refuse_full_supplied, PriceArgs, ReadArgs, SelectionArgs,
};
use crate::render::transcript::print_transcript;
use crate::render::usage::render_usage;
use crate::render::views::{render_brief, render_lineage};
use crate::render::{
    print_history_pin, print_json, print_selection_warnings, render_locate, render_workset,
};
use crate::{liveness, misuse, self_token, t3_reference};

#[allow(clippy::too_many_arguments)]
pub(crate) fn read(
    session: String,
    harness: Option<String>,
    native_store: Option<String>,
    native_root: Option<PathBuf>,
    native_file: Option<PathBuf>,
    reference: Option<String>,
    head: bool,
    bound: Option<String>,
    from_offset: Option<u64>,
    before: Option<String>,
    after: Option<String>,
    items: usize,
    bytes: ByteSize,
    read_bytes: ByteSize,
    kind: Vec<String>,
    json: bool,
    input: Vec<PathBuf>,
    input_format: Option<String>,
    remote: Option<String>,
) -> Result<()> {
    use agent_tapes_core::recording::{
        self, Direction, Limits, NativeCoordinate, Position, Recording,
    };
    use agent_tapes_core::NativeStore;
    let result = (|| -> Result<recording::Page> {
        if !input.is_empty() || input_format.is_some() {
            return Err(misuse(
                "`tapes read` pages installed native recordings with file/database cursors and does not accept --input. \
                 For supplied inputs (including --input-format cos), use `tapes timeline <id> --input PATH --sizes` \
                 and `tapes show <id> --input PATH --turns FIRST..LAST` (or `--tail all`).",
            ));
        }
        if remote.is_some() {
            return Err(misuse(
                "`tapes read` pages local native recordings and does not accept --remote. \
                 Use `tapes show <id> --remote HOST` or `tapes list --remote HOST`.",
            ));
        }
        if [
            head,
            before.is_some(),
            after.is_some(),
            from_offset.is_some(),
        ]
        .into_iter()
        .filter(|selected| *selected)
        .count()
            > 1
        {
            return Err(misuse(
                "--head conflicts with --before, --after and --from-offset; select one direction",
            ));
        }
        let before = before.as_deref().map(Position::parse).transpose()?;
        let after = after.as_deref().map(Position::parse).transpose()?;
        let bound = bound.as_deref().map(Position::parse).transpose()?;
        let mut limits = Limits::default()
            .with_items(items)
            .with_bytes(bytes.get_usize())
            .with_scan_bytes(read_bytes.get_usize())
            .with_kinds(
                kind.iter()
                    .map(|kind| kind.parse())
                    .collect::<Result<Vec<_>>>()?,
            );
        if let Some(bound) = bound {
            limits = limits.with_bound(bound);
        }
        limits.validate()?;
        let mut harness = harness;
        let mut session = Some(session);
        t3_reference::rewrite(
            &mut session,
            &mut [],
            &mut harness,
            if native_store.is_some() {
                t3_reference::Origin::Supplied
            } else {
                t3_reference::Origin::Installed
            },
        )?;
        let mut session = session.expect("read has a required session argument");
        if session == self_token::TOKEN {
            let detected = self_token::detect(|name| std::env::var(name).ok())?;
            if harness
                .as_deref()
                .is_some_and(|harness| harness != detected.harness)
            {
                return Err(anyhow!("{} conflicts with --harness", detected.report()));
            }
            eprintln!("Note: {}.", detected.report());
            session = detected.id;
            harness = Some(detected.harness.to_owned());
        }
        let mut stores = if let Some(name) = native_store {
            let root =
                native_root.ok_or_else(|| anyhow!("--native-store requires --native-root"))?;
            vec![match (name.as_str(), native_file) {
                ("antigravity", Some(_)) => {
                    return Err(anyhow!(
                        "Antigravity reads a T3 home or antigravity-cli directory containing conversation databases and transcripts; --native-file is unsupported for antigravity"
                    ));
                }
                ("antigravity", None) => antigravity_native_store(&root)?,
                ("claude", Some(file)) => NativeStore::claude_file(file),
                ("codex", Some(file)) => NativeStore::codex_file(file),
                ("pi", Some(file)) => NativeStore::pi_file(file),
                ("claude", None) => NativeStore::claude(root.join("projects")),
                ("codex", None) => NativeStore::codex(root.join("sessions")),
                ("pi", None) => NativeStore::pi(root.join("sessions")),
                ("opencode", _) => {
                    return Err(anyhow!(
                        "OpenCode uses an API or database, not a configuration root; --native-store opencode is unsupported"
                    ));
                }
                _ => {
                    return Err(anyhow!(
                        "--native-store must be antigravity, claude, codex, or pi"
                    ));
                }
            }]
        } else {
            recording::native_stores()
        };
        if let Some(harness) = harness {
            stores.retain(|store| store.harness().as_str() == harness);
        }
        let mut recording = Recording::resolve(&stores, &session)?;
        if let Some(reference) = reference {
            recording = recording.child(&reference)?;
        }
        let native = from_offset
            .map(|offset| recording.position_from_native(NativeCoordinate::ByteOffset(offset)))
            .transpose()?;
        let direction = if head {
            Direction::Head
        } else if let Some(position) = &before {
            Direction::Before(position)
        } else if let Some(position) = after.as_ref().or(native.as_ref()) {
            Direction::Forwards(position)
        } else {
            Direction::Tail
        };
        recording.page(direction, &limits)
    })();
    let page = match result {
        Ok(page) => page,
        Err(error) => {
            if json {
                let refusal = error
                    .downcast_ref::<recording::Refusal>()
                    .map(serde_json::to_value)
                    .transpose()?
                    .unwrap_or_else(
                        || serde_json::json!({"kind":"invalid-input", "reason":error.to_string()}),
                    );
                println!(
                    "{}",
                    serde_json::json!({"schema":"tapes-recording-error/1", "refusal":refusal, "retryable":agent_tapes_core::transient::is_transient(&error)})
                );
            }
            return Err(error);
        }
    };
    if json {
        use std::io::Write as _;
        let stdout = std::io::stdout();
        let mut output = stdout.lock();
        serde_json::to_writer(&mut output, &page)?;
        writeln!(output)?;
    } else {
        for item in &page.items {
            if let Some(tool) = &item.tool {
                println!(
                    "[{:?}] {} {}",
                    item.kind,
                    tool.name.as_deref().unwrap_or(""),
                    item.call_id.as_deref().unwrap_or("")
                );
                let payload = if item.kind == recording::Kind::ToolCall {
                    &tool.arguments
                } else {
                    &tool.output
                };
                if let Some(payload) = payload {
                    println!("{}", **payload);
                }
            } else {
                println!("[{:?}] {}", item.kind, item.text);
            }
        }
        println!("Start: {}\nEnd: {}", page.start.as_str(), page.end.as_str());
        println!(
            "Stop: {:?}; {} item bytes; {} source bytes read; {} pending bytes",
            page.stop, page.item_bytes, page.bytes_read, page.pending_bytes
        );
        for note in &page.notes {
            eprintln!("{note}");
        }
    }
    Ok(())
}

pub(crate) fn page(
    selection: SelectionArgs,
    cursor: Option<String>,
    pin: bool,
    bytes: ByteSize,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    if selection.input.supplied() {
        return Err(misuse(
            "--input is not supported by page; supplied exports have no installed history cursor. \
             Use `tapes timeline <id> --input PATH --sizes` and `tapes show <id> --input PATH --turns FIRST..LAST` (or `--tail all`).",
        ));
    }
    let cursor = agent_tapes_core::history::walk_cursor(pin, cursor.as_deref())?;
    let latest_warnings = selection.latest_warnings(&selection.input.backends()?)?;
    print_selection_warnings(&latest_warnings);
    let page = agent_tapes_core::history::page_with_backends(
        &selection.input.backends()?,
        selection.selection(),
        cursor,
        bytes.get_usize(),
    )?;
    if json {
        println!("{}", serde_json::to_string(&page)?);
    } else {
        println!(
            "{} ({}): bytes {}..{} of {}; {} malformed records, {} skipped fragment bytes",
            page.session.id,
            page.session.harness(),
            page.start,
            page.end,
            page.source_bytes,
            page.skipped_records,
            page.skipped_fragment_bytes
        );
        if let Some(pin) = &page.pin {
            println!(
                "Pinned {} bytes in {} chunks of {} bytes; verified {} bytes",
                pin.pinned_bytes, pin.chunks, pin.chunk_bytes, pin.verification_bytes
            );
        }
        for turn in &page.turns {
            println!("[{} #{}] {}", human_speaker(turn), turn.ordinal, turn.text);
        }
        if let Some(cursor) = page.next_cursor {
            println!("Next cursor: {cursor}");
        }
    }
    Ok(())
}

pub(crate) fn history_search(
    selection: SelectionArgs,
    cursor: Option<String>,
    pin: bool,
    bytes: ByteSize,
    pages: usize,
    search: String,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    if selection.input.supplied() {
        return Err(misuse(
            "--input is not supported by history-search; supplied exports have no installed history cursor. \
             Use `tapes list --input PATH --search TEXT` or `tapes show <id> --input PATH --turns FIRST..LAST`.",
        ));
    }
    let cursor = agent_tapes_core::history::walk_cursor(pin, cursor.as_deref())?;
    let latest_warnings = selection.latest_warnings(&selection.input.backends()?)?;
    print_selection_warnings(&latest_warnings);
    let report = agent_tapes_core::history::search_with_backends(
        &selection.input.backends()?,
        selection.selection(),
        cursor,
        bytes.get_usize(),
        pages,
        &search,
    )?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "{} pages, {} bytes read; {} malformed records, {} skipped fragment bytes",
            report.pages_read,
            report.bytes_read,
            report.skipped_records,
            report.skipped_fragment_bytes
        );
        print_history_pin(&report.reads);
        for found in report.matches {
            println!(
                "[page {}..{} page-local #{} {}{}] {}",
                found.page_start,
                found.page_end,
                found.ordinal,
                found.kind.label(),
                found
                    .ts
                    .map(|ts| format!(" {}", human_timestamp(ts)))
                    .unwrap_or_default(),
                found.text
            );
        }
        if report.matches_truncated {
            println!("Match output stopped at 100 records.");
        }
        if let Some(cursor) = report.next_cursor {
            println!("Unsearched history remains. Next cursor: {cursor}");
        }
    }
    Ok(())
}

pub(crate) fn metadata(
    selection: SelectionArgs,
    cursor: Option<String>,
    pin: bool,
    bytes: ByteSize,
    pages: usize,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    if selection.input.supplied() {
        return Err(misuse(
            "--input is not supported by metadata; supplied exports have no installed history cursor. \
             Use `tapes show <id> --input PATH --json` to inspect recorded metadata.",
        ));
    }
    let cursor = agent_tapes_core::history::walk_cursor(pin, cursor.as_deref())?;
    let latest_warnings = selection.latest_warnings(&selection.input.backends()?)?;
    print_selection_warnings(&latest_warnings);
    let report = agent_tapes_core::history::metadata_with_backends(
        &selection.input.backends()?,
        selection.selection(),
        cursor,
        bytes.get_usize(),
        pages,
    )?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("Recorded model observations: {} pages, {} bytes; {} malformed records, {} skipped fragment bytes", report.pages_read, report.bytes_read, report.skipped_records, report.skipped_fragment_bytes);
        print_history_pin(&report.reads);
        for observation in report.observations {
            match observation.timestamp {
                Some(timestamp) => println!(
                    "{} {}",
                    observation.model.identity(),
                    human_timestamp(timestamp)
                ),
                None => println!("{}", observation.model.identity()),
            }
        }
        if report.observations_truncated {
            println!("Observation output stopped at 100 records.");
        }
        if let Some(cursor) = report.next_cursor {
            println!("Unread metadata history remains. Next cursor: {cursor}");
        }
    }
    Ok(())
}

pub(crate) fn child(
    selection: SelectionArgs,
    read: ReadArgs,
    reference: String,
    tail: usize,
    full: bool,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    if full {
        refuse_full_supplied(&selection.input)?;
    }
    if selection.input.supplied() {
        return Err(anyhow!(
            "--input is not supported by child; supplied exports have no child store"
        ));
    }
    let child_backends = if full {
        selection.input.backends()?
    } else {
        read.backends(&selection.input)?
    };
    let latest_warnings = selection.latest_warnings(&child_backends)?;
    print_selection_warnings(&latest_warnings);
    let child = if full {
        agent_tapes_core::child::read_full_with_backends(
            &child_backends,
            selection.selection(),
            &reference,
            tail,
        )?
    } else {
        agent_tapes_core::child::read_with_backends(
            &child_backends,
            selection.selection(),
            &reference,
            tail,
        )?
    };
    if json {
        println!("{}", serde_json::to_string(&child)?);
    } else {
        println!(
            "Child {} of {} ({})",
            child.reference,
            child.parent.id,
            child.parent.harness()
        );
        print_transcript(&child.transcript, false, None);
        print!("{}", render_usage(&child.usage));
        if !child.ending.facts.is_empty() {
            println!(
                "Ending facts: {}",
                child
                    .ending
                    .facts
                    .iter()
                    .map(|fact| fact.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !child.ending.incomplete.is_empty() {
            println!(
                "Incomplete: {}",
                child
                    .ending
                    .incomplete
                    .iter()
                    .map(|cause| cause.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    Ok(())
}

pub(crate) fn lineage(
    selection: SelectionArgs,
    read: ReadArgs,
    full: bool,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    read.refuse_supplied(&selection.input)?;
    if full {
        refuse_full_supplied(&selection.input)?;
    }
    let lineage_backends = if selection.input.supplied() || full {
        selection.input.backends()?
    } else {
        read.backends(&selection.input)?
    };
    let latest_warnings = if selection.input.supplied() {
        Vec::new()
    } else {
        selection.latest_warnings(&lineage_backends)?
    };
    print_selection_warnings(&latest_warnings);
    let lineage = if full {
        agent_tapes_core::lineage_full_with_backends(&lineage_backends, selection.selection())?
    } else {
        agent_tapes_core::lineage_with_backends(&lineage_backends, selection.selection())?
    };
    if json {
        print_json(&lineage, &selection.input)?;
    } else {
        print!("{}", render_lineage(&lineage));
    }
    Ok(())
}

pub(crate) fn brief(
    selection: SelectionArgs,
    read: ReadArgs,
    prices: PriceArgs,
    tail: usize,
    json: bool,
) -> Result<()> {
    selection.validate_input()?;
    read.refuse_supplied(&selection.input)?;
    let installed_backends = (!selection.input.supplied())
        .then(|| read.backends(&selection.input))
        .transpose()?;
    let latest_warnings = installed_backends.as_deref().map_or_else(
        || Ok(Vec::new()),
        |backends| selection.latest_warnings(backends),
    )?;
    print_selection_warnings(&latest_warnings);
    let prices = prices.table()?;
    let brief = if selection.input.supplied() {
        let backends = selection.input.backends()?;
        agent_tapes_core::brief_priced_with_backends(
            &backends,
            selection.selection(),
            tail,
            prices.as_ref(),
        )?
    } else {
        let mut brief = agent_tapes_core::brief_priced_with_backends(
            installed_backends.as_deref().expect("installed backends"),
            selection.selection(),
            tail,
            prices.as_ref(),
        )?;
        liveness::annotate_brief(&mut brief);
        brief
    };
    if json {
        print_json(&brief, &selection.input)?;
    } else {
        print!("{}", render_brief(&brief));
    }
    Ok(())
}

pub(crate) fn workset(
    selection: SelectionArgs,
    bundle: PathBuf,
    lane_bytes: ByteSize,
) -> Result<()> {
    selection.validate_input()?;
    if selection.input.supplied() {
        return Err(anyhow!(
            "workset reads installed recordings in full; a supplied input is not one"
        ));
    }
    agent_tapes_core::workset::check_lane_bytes(lane_bytes.get())?;
    let backends = selection.input.backends()?;
    print_selection_warnings(&selection.latest_warnings(&backends)?);
    let mut workset = agent_tapes_core::workset::build_with_backends(
        &backends,
        selection.selection(),
        lane_bytes.get(),
        Some(&bundle),
    )?;
    liveness::annotate_workset(&mut workset);
    let path = agent_tapes_core::workset::write_manifest(&bundle, &workset)?;
    print!("{}", render_workset(&workset, &path));
    Ok(())
}

pub(crate) fn locate(
    workset: PathBuf,
    refs: Option<PathBuf>,
    text_bytes: ByteSize,
    json: bool,
) -> Result<()> {
    use agent_tapes_core::locate;
    if text_bytes.get_usize() > locate::MAX_TEXT_BYTES {
        return Err(anyhow!(
            "--text-bytes must be at most {} bytes; got {}",
            locate::MAX_TEXT_BYTES,
            text_bytes.get()
        ));
    }
    let frozen = locate::read_manifest(&workset)?;
    let refs = refs
        .as_deref()
        .map(locate::read_refs)
        .transpose()?
        .unwrap_or_default();
    let report = locate::locate_with_backends(
        &agent_tapes_core::backend::backends(),
        &frozen,
        &refs,
        text_bytes.get_usize(),
    )?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        print!("{}", render_locate(&report));
    }
    Ok(())
}
