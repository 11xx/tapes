//! Human-readable and JSON output renderers.

pub(crate) mod change_usage;
pub(crate) mod exchange;
pub(crate) mod transcript;
pub(crate) mod usage;
pub(crate) mod views;

use agent_tapes_core::bundle::{Bundle, BundleFile};
use agent_tapes_core::model::{
    human_bytes, human_timestamp, human_title, LiveState, Session, SourceDescriptor,
};
use agent_tapes_core::BulkExport;
use anyhow::{anyhow, Result};
use serde::Serialize;

use crate::cli::InputArgs;

pub(crate) fn render_locate(report: &agent_tapes_core::locate::Locate) -> String {
    use agent_tapes_core::projection::single_line;
    use std::fmt::Write as _;
    let mut out = String::new();
    for source in &report.sources {
        let _ = write!(out, "{} {}", source.key, source.state.label());
        if let Some(length) = source.source_length {
            let _ = write!(out, " length={length}");
        }
        if let Some(diagnostic) = &source.diagnostic {
            let _ = write!(out, ": {}", single_line(diagnostic));
        }
        out.push('\n');
    }
    if report.stale {
        out.push_str("stale: a source changed since the workset was frozen\n");
    }
    for (outcome, count) in &report.counts {
        let _ = writeln!(out, "{} {count}", outcome.label());
    }
    out
}

pub(crate) fn render_workset(
    workset: &agent_tapes_core::workset::Workset,
    path: &std::path::Path,
) -> String {
    use agent_tapes_core::projection::single_line;
    use std::fmt::Write as _;
    let mut out = format!("{}\n", path.display());
    for source in &workset.sources {
        let _ = write!(
            out,
            "{} {} {} {}",
            source.key,
            source.role_label(),
            source.harness,
            single_line(&source.session_id)
        );
        if let Some(reference) = &source.reference {
            let _ = write!(out, " ({})", single_line(reference));
        }
        match (&source.lanes, &source.coverage, &source.diagnostic) {
            (Some(lanes), Some(coverage), _) => {
                let _ = writeln!(out, ": {} turns in {} lanes", coverage.turns, lanes.len());
            }
            (_, _, Some(diagnostic)) => {
                let _ = writeln!(out, ": unreadable: {}", single_line(diagnostic));
            }
            _ => out.push('\n'),
        }
    }
    out
}

pub(crate) fn print_json<T: Serialize>(value: &T, input: &InputArgs) -> Result<()> {
    let body = serde_json::to_string(value)?;
    if input.supplied()
        && !input.output_bytes.is_unlimited()
        && body.len() as u64 > input.output_bytes.get()
    {
        return Err(anyhow!(
            "serialized output ({} bytes) exceeds --output-bytes limit of {} bytes \
             (narrow with --tail N, --turns FIRST..LAST, --turn-chars N, or raise --output-bytes / pass `--output-bytes unlimited`)",
            body.len(),
            input.output_bytes.get()
        ));
    }
    println!("{body}");
    Ok(())
}

pub(crate) fn print_json_with_selection_warnings<T: Serialize>(
    value: &T,
    input: &InputArgs,
    warnings: &[String],
) -> Result<()> {
    if warnings.is_empty() {
        return print_json(value, input);
    }
    let mut value = serde_json::to_value(value)?;
    if let serde_json::Value::Object(object) = &mut value {
        object.insert(
            "selection_warnings".to_owned(),
            serde_json::to_value(warnings)?,
        );
    }
    print_json(&value, input)
}

pub(crate) fn print_history_pin(reads: &[agent_tapes_core::model::ReadEvidence]) {
    if let Some(digest) = reads
        .first()
        .and_then(|read| read.source_prefix_digest.as_ref())
    {
        let verified: u64 = reads
            .iter()
            .flat_map(|read| &read.ranges)
            .filter(|range| range.kind == agent_tapes_core::model::ReadRangeKind::Verification)
            .map(|range| range.span.end - range.span.start)
            .sum();
        println!(
            "Pinned {} bytes; verified {} bytes",
            digest.span.end, verified
        );
    }
}

pub(crate) fn print_selection_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("Warning: {warning}.");
    }
}

/// `count noun`, the noun plural unless the count is one.
pub(crate) fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// A tagged value's tag, as it serializes.
pub(crate) fn serde_kebab_tag<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value["reason"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn serde_kebab(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn print_full_search(result: &agent_tapes_core::SessionList) {
    if let Some(search) = &result.full_search {
        println!(
            "Sessions read: {}; selection truncated: {}",
            search.sessions_read, search.selection_truncated
        );
        for coverage in &search.coverage {
            println!(
                "{} {}: whole={}, matches_truncated={}",
                coverage.harness,
                coverage.session,
                coverage.whole_recording_read,
                coverage.matches_truncated
            );
            for found in &coverage.matches {
                println!(
                    "  {} {:?} {:?} {:?}",
                    found.ordinal, found.kind, found.ts, found.record_ref
                );
            }
        }
    }
}

pub(crate) fn print_session_list(sessions: &[Session]) {
    if sessions.is_empty() {
        return;
    }
    println!("ID\tLIVE\tHARNESS\tMODEL\tSTATUS\tTITLE\tDIRECTORY\tLAST ACTIVITY");
    for session in sessions {
        let model = session
            .model
            .as_ref()
            .map_or_else(String::new, |model| model.identity());
        let status = session
            .model_observation
            .as_ref()
            .map_or_else(String::new, |status| {
                match (status.mixed, status.attribution_uncertain) {
                    (true, true) => "mixed,uncertain".to_owned(),
                    (true, false) => "mixed".to_owned(),
                    (false, true) => "uncertain".to_owned(),
                    (false, false) => "".to_owned(),
                }
            });
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            session.id,
            live_label(session),
            session.harness(),
            model,
            status,
            human_title(session),
            session
                .directory
                .as_deref()
                .map_or_else(String::new, |path| path.display().to_string()),
            session
                .last_activity_at
                .map_or_else(|| "unavailable".to_owned(), human_timestamp)
        );
    }
}

pub(crate) fn source_harness(source: &SourceDescriptor) -> &str {
    source.recorded_harness.as_deref().unwrap_or(&source.origin)
}

fn live_label(session: &Session) -> &'static str {
    match session.live {
        Some(LiveState::Working) => "working",
        Some(LiveState::Idle) => "idle",
        None => "",
    }
}

pub(crate) fn print_availability_note(result: &agent_tapes_core::SessionList) {
    print_diagnostics(
        result.scan_truncated,
        result.scanned,
        &result.unreadable,
        &result.unsearched,
        &result.partial_search,
        &result.unavailable,
    );
    print_unplaced_note(result.unplaced.as_ref(), result.scanned);
}

fn format_unplaced_note(
    unplaced: Option<&agent_tapes_core::Unplaced>,
    scanned: usize,
) -> Option<String> {
    let unplaced = unplaced?;
    let examples = unplaced
        .examples
        .iter()
        .map(|directory| directory.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let more = if unplaced.directories > unplaced.examples.len() {
        ", …"
    } else {
        ""
    };
    let noun = if unplaced.directories == 1 {
        "directory"
    } else {
        "directories"
    };
    Some(format!(
        "Not placed: the bounded scan excluded {} distinct recorded {noun} among {scanned} inspected candidates; their sessions' membership in this project cannot be proven (examples: {examples}{more}). `tapes list --global --directory <substring>` reaches them.",
        unplaced.directories
    ))
}

pub(crate) fn print_unplaced_note(unplaced: Option<&agent_tapes_core::Unplaced>, scanned: usize) {
    if let Some(note) = format_unplaced_note(unplaced, scanned) {
        println!("{note}");
    }
}

pub(crate) fn eprint_unplaced_note(unplaced: Option<&agent_tapes_core::Unplaced>, scanned: usize) {
    if let Some(note) = format_unplaced_note(unplaced, scanned) {
        eprintln!("{note}");
    }
}

/// What a listing could not reach, stated the same way wherever a listing
/// backs the answer: a set that stopped short is a view, not the store.
pub(crate) fn print_diagnostics(
    scan_truncated: bool,
    scanned: usize,
    unreadable: &[String],
    unsearched: &[String],
    partial_search: &[String],
    unavailable: &[String],
) {
    if scan_truncated {
        println!(
            "The search stopped early after {scanned} candidates; older sessions were not inspected. \
             Raise --limit to widen the scan, or `tapes export` a session once it is found."
        );
    }
    for session in unreadable {
        println!("Unreadable: {session}");
    }
    print_search_diagnostics("Unsearched", unsearched);
    print_search_diagnostics("Partial search", partial_search);
    if unavailable.is_empty() {
        return;
    }
    if agent_tapes_core::backend::backends()
        .iter()
        .all(|backend| unavailable.iter().any(|name| name == backend.harness()))
    {
        println!("No harnesses available.");
    }
    println!("Unavailable: {}", unavailable.join(", "));
}

/// The manifest is the whole stdout contract for `export`: three paths, three
/// sizes, in the order a rescuer should read them.
pub(crate) fn print_manifest(bundle: &Bundle) {
    for file in bundle.files() {
        print_bundle_file(file);
    }
}

/// A selection prints each bundle's manifest in selection order, then the one
/// file that spans them.
pub(crate) fn print_selection_manifest(export: &BulkExport) {
    for bundle in &export.bundles {
        print_manifest(bundle);
    }
    print_bundle_file(&export.manifest_file);
}

fn print_bundle_file(file: &BundleFile) {
    println!("{}\t{}", file.path.display(), human_bytes(file.bytes));
}

pub(crate) fn live_marker(session: &Session) -> String {
    match session.live {
        Some(LiveState::Working) => " [working]".to_owned(),
        Some(LiveState::Idle) => " [idle]".to_owned(),
        None => String::new(),
    }
}

/// A transcript read from another machine names it in the header, so a human
/// reader cannot mistake a replica's recording for one of this machine's.
pub(crate) fn replica_marker(session: &Session) -> String {
    session
        .source
        .replica
        .as_deref()
        .map_or_else(String::new, |destination| {
            format!(" [replica {destination}]")
        })
}

fn print_search_diagnostics(label: &str, diagnostics: &[String]) {
    let mut groups = std::collections::BTreeMap::<(String, String), usize>::new();
    for diagnostic in diagnostics {
        let (harness, reason) = diagnostic
            .split_once(" session ")
            .and_then(|(harness, rest)| rest.split_once(": ").map(|(_, reason)| (harness, reason)))
            .unwrap_or_else(|| diagnostic.split_once(' ').unwrap_or((diagnostic, "")));
        *groups
            .entry((harness.to_owned(), reason.to_owned()))
            .or_default() += 1;
    }
    for ((harness, reason), count) in groups {
        println!("{label}: {harness}: {reason} ({count})");
    }
}
