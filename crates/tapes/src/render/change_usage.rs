//! Human-readable and JSON renderers for change-usage and family-usage views.

use agent_tapes_core::model::human_timestamp;
use agent_tapes_core::pricing::ListPriceEstimate;
use agent_tapes_core::usage::UsageTally;
use anyhow::Result;

use super::usage::{
    estimate_cell, estimate_incomplete, render_accounting, render_cost_coverage,
    render_disjoint_sum, render_estimate_lines, render_identity_bounds, render_unexplained,
    tally_cells,
};
use super::{counted, serde_kebab, serde_kebab_tag};

/// A change view's JSON: the core's answer, with `detail` saying whether the
/// per-row evidence, the unselected list, the sessions and the evidence
/// files are present. Without detail those keys are left out; every other
/// figure, `totals.unselected` among them, is kept.
pub(crate) fn change_usage_json(
    usage: &agent_tapes_core::change_usage::ChangeUsage,
    detail: bool,
) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(usage)?;
    let serde_json::Value::Object(object) = &mut value else {
        return Ok(value);
    };
    object.insert("detail".to_owned(), serde_json::Value::Bool(detail));
    if detail {
        return Ok(value);
    }
    for key in ["unselected", "sessions", "evidence"] {
        object.remove(key);
    }
    for list in ["rows", "uncommitted", "labelled"] {
        if let Some(serde_json::Value::Array(items)) = object.get_mut(list) {
            for item in items {
                if let serde_json::Value::Object(item) = item {
                    item.remove("evidence");
                }
            }
        }
    }
    if let Some(serde_json::Value::Object(totals)) = object.get_mut("totals") {
        totals.remove("evidence");
    }
    Ok(value)
}

/// Token counts at a glance: exact below a thousand, then one decimal of
/// `K`, `M` or `B`, a value that rounds up to a thousand of a unit taking
/// the next one.
fn compact_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let units = [(1_000u128, 'K'), (1_000_000, 'M'), (1_000_000_000, 'B')];
    let tokens = u128::from(tokens);
    let mut index = 0;
    loop {
        let (unit, suffix) = units[index];
        let tenths = (tokens * 10 + unit / 2) / unit;
        if tenths >= 10_000 && index + 1 < units.len() {
            index += 1;
            continue;
        }
        return format!("{}.{}{suffix}", tenths / 10, tenths % 10);
    }
}

/// A list-price estimate as money: `$12.41` in USD, `12.41 EUR` otherwise,
/// a bound as `low–high`, with the reasons an incomplete estimate gives.
fn compact_price(estimate: &ListPriceEstimate) -> (String, Option<String>) {
    let money = |amount: f64| {
        let figure = if amount > 0.0 && amount < 0.01 {
            "<".to_owned()
        } else {
            String::new()
        };
        let value = if figure.is_empty() {
            format!("{amount:.2}")
        } else {
            "0.01".to_owned()
        };
        if estimate.currency == "USD" {
            format!("{figure}${value}")
        } else {
            format!("{figure}{value} {}", estimate.currency)
        }
    };
    let text = match (estimate.amount, estimate.at_least, estimate.at_most) {
        (Some(amount), _, _) => money(amount),
        (None, Some(low), Some(high)) if estimate.currency == "USD" => {
            format!("{}–{}", money(low), money(high))
        }
        (None, Some(low), Some(high)) => {
            format!("{low:.2}–{high:.2} {}", estimate.currency)
        }
        _ => "-".to_owned(),
    };
    match estimate_incomplete(estimate) {
        Some(incomplete) => (format!("{text}*"), Some(incomplete)),
        None => (text, None),
    }
}

/// Blanks each row's leading cells that repeat the row above, from the
/// first column up to the first that differs.
fn blank_repeated_leads(rows: &mut [Vec<String>], leading: usize) {
    let mut previous: Vec<String> = Vec::new();
    for row in rows {
        let current: Vec<String> = row.iter().take(leading).cloned().collect();
        for (cell, above) in row.iter_mut().zip(&previous).take(leading) {
            if cell != above {
                break;
            }
            cell.clear();
        }
        previous = current;
    }
}

/// Rows as columns two spaces apart, text left-aligned and the columns
/// `right` names right-aligned.
fn aligned(indent: &str, rows: &[Vec<String>], right: &[bool]) -> Vec<String> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(column, cell)| {
                    if right.get(column).copied().unwrap_or(false) {
                        format!("{cell:>width$}", width = widths[column])
                    } else {
                        format!("{cell:<width$}", width = widths[column])
                    }
                })
                .collect();
            format!("{indent}{}", cells.join("  "))
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// A change view: its selected rows and their total, with what lies
/// outside the selection and the sessions' wholes as one line each, or,
/// with `detail`, every part the view holds.
pub(crate) fn render_change_usage(
    usage: &agent_tapes_core::change_usage::ChangeUsage,
    detail: bool,
) -> String {
    use agent_tapes_core::change_usage::{Asked, Dimension, MergeGroup, Tally};
    use std::cell::RefCell;
    let short = |sha: &str| sha.chars().take(10).collect::<String>();
    let priced = usage.totals.sessions.list_price_estimate.is_some();
    let incomplete: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let price = |estimate: Option<&ListPriceEstimate>| {
        let Some(estimate) = estimate else {
            return "-".to_owned();
        };
        let (text, reasons) = compact_price(estimate);
        if let Some(reasons) = reasons {
            let mut incomplete = incomplete.borrow_mut();
            if !incomplete.contains(&reasons) {
                incomplete.push(reasons);
            }
        }
        text
    };
    let total_tokens = |tally: &Tally| tally.disjoint.as_ref().and_then(|disjoint| disjoint.total);
    let tokens = |tally: &Tally| match total_tokens(tally) {
        None => "-".to_owned(),
        Some(total) if detail => total.to_string(),
        Some(total) => compact_tokens(total),
    };
    let cells = |tally: &Tally| {
        let mut cells = vec![tally.requests.to_string(), tokens(tally)];
        if priced {
            cells.push(price(tally.list_price_estimate.as_ref()));
        }
        cells
    };
    let figures = ["REQUESTS", "TOKENS", "LIST PRICE"];
    let figure_count = if priced { 3 } else { 2 };
    let asked = match &usage.selection {
        Asked::Commits { revisions } => format!("commits {}", revisions.join(", ")),
        Asked::Range { range } => format!("range {range}"),
        Asked::Branch {
            branch, resolved, ..
        } => format!("branch {branch} ({})", serde_kebab(resolved)),
        Asked::CommitsFrom { source, revisions } => {
            format!("{revisions} revisions from {source}")
        }
        Asked::PullRequest(pr) => format!(
            "pull request #{} ({}, {})",
            pr.number,
            serde_kebab(&pr.state),
            serde_kebab(&pr.method)
        ),
        Asked::Session { session } => format!("session {}:{}", session.harness, session.id),
        Asked::Window { from, to } => format!(
            "window {}..{}",
            human_timestamp(*from),
            human_timestamp(*to)
        ),
    };
    let mut out = format!(
        "Change usage of {asked} in {}: {}, {}",
        usage.repository.root.display(),
        counted(usage.commits.len(), "commit"),
        counted(usage.sessions.len(), "session"),
    );
    if detail {
        let tiers: Vec<String> = usage.tiers.iter().map(serde_kebab).collect();
        out.push_str(&format!(", tiers {}", tiers.join(", ")));
    }
    out.push('\n');
    if let Asked::PullRequest(pr) = &usage.selection {
        out.push_str(&format!(
            "Pull request #{} {:?}: {}, method {} ({})\n  base {}, head {}; created {}",
            pr.number,
            pr.title,
            serde_kebab(&pr.state),
            serde_kebab(&pr.method),
            pr.rule,
            pr.base,
            pr.head,
            human_timestamp(pr.created_at)
        ));
        if let Some(ended) = pr.ended_at {
            let how = if pr.state == agent_tapes_core::pull_request::State::Merged {
                "merged"
            } else {
                "closed"
            };
            out.push_str(&format!(", {how} {}", human_timestamp(ended)));
        }
        out.push('\n');
        if let Some(why) = &pr.unrecognized {
            out.push_str(&format!("  no rule fits: {why}\n"));
        }
        if !pr.widened.is_empty() {
            out.push_str(&format!(
                "  evidence for {} admitted over the pull request's lifetime\n",
                pr.widened
                    .iter()
                    .map(|sha| short(sha))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !pr.missing.is_empty() {
            out.push_str(&format!(
                "  {} of {} listed commits are not in the repository: {}\n",
                pr.missing.len(),
                pr.listed,
                pr.missing
                    .iter()
                    .map(|sha| short(sha))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let subject = |row: &agent_tapes_core::change_usage::Row| {
        let subject = row.subject.clone().unwrap_or_default();
        let suffix = row
            .key
            .label
            .as_ref()
            .map(|label| format!(" [work {label}]"))
            .unwrap_or_default();
        if detail {
            return format!("{subject}{suffix}");
        }
        let budget = 50usize.saturating_sub(suffix.chars().count());
        if subject.chars().count() > budget {
            let cut: String = subject.chars().take(budget.saturating_sub(1)).collect();
            format!("{cut}…{suffix}")
        } else {
            format!("{subject}{suffix}")
        }
    };
    let value = |row: &agent_tapes_core::change_usage::Row, dimension: &Dimension| match dimension {
        Dimension::Commit => row.key.commit.as_deref().map(short).unwrap_or_default(),
        Dimension::Merge => match &row.key.merge {
            Some(MergeGroup::Merge { sha, subject }) => format!("{} {subject}", short(sha)),
            Some(MergeGroup::Mainline { sha, .. }) => format!("{} (on the mainline)", short(sha)),
            Some(MergeGroup::Unmerged) | None => "unmerged".to_owned(),
        },
        Dimension::Agent => row.key.agent.clone().unwrap_or_default(),
        Dimension::Role => row
            .key
            .role
            .map(|role| role.as_str().to_owned())
            .unwrap_or_default(),
        Dimension::Tier => row
            .key
            .tier
            .map(|tier| tier.as_str().to_owned())
            .unwrap_or_default(),
        Dimension::Session => row
            .key
            .session
            .as_ref()
            .map(|session| format!("{}:{}", session.harness, session.id))
            .unwrap_or_default(),
    };
    let mut shown: Vec<&Dimension> = Vec::new();
    for dimension in &usage.by {
        let constant = matches!(
            dimension,
            Dimension::Agent | Dimension::Role | Dimension::Tier
        ) && !usage.rows.is_empty()
            && usage
                .rows
                .iter()
                .all(|row| value(row, dimension) == value(&usage.rows[0], dimension));
        if constant && !detail {
            let name = match dimension {
                Dimension::Agent => "Agent",
                Dimension::Role => "Role",
                _ => "Tier",
            };
            out.push_str(&format!("{name}: {}\n", value(&usage.rows[0], dimension)));
        } else {
            shown.push(dimension);
        }
    }
    let mut header: Vec<String> = Vec::new();
    let mut right: Vec<bool> = Vec::new();
    for dimension in &shown {
        let names: &[&str] = match dimension {
            Dimension::Commit => &["COMMIT", "SUBJECT"],
            Dimension::Merge => &["MERGE"],
            Dimension::Agent => &["AGENT"],
            Dimension::Role => &["ROLE"],
            Dimension::Tier => &["TIER"],
            Dimension::Session => &["SESSION"],
        };
        header.extend(names.iter().map(|name| (*name).to_owned()));
        right.extend(names.iter().map(|_| false));
    }
    let leading = header.len();
    header.extend(
        figures[..figure_count]
            .iter()
            .map(|name| (*name).to_owned()),
    );
    right.extend(std::iter::repeat_n(true, figure_count));
    if detail {
        header.push("EVIDENCE (TIER/BASIS REQUESTS)".to_owned());
        right.push(false);
    }
    let evidence_cell = |evidence: &[agent_tapes_core::change_usage::EvidenceTally]| {
        evidence
            .iter()
            .map(|evidence| {
                format!(
                    "{}/{} {}",
                    evidence.tier.as_str(),
                    evidence.basis.as_str(),
                    evidence.tally.requests
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut table = vec![header];
    for row in &usage.rows {
        let mut line = Vec::new();
        for dimension in &shown {
            if let Dimension::Commit = dimension {
                line.push(value(row, dimension));
                line.push(subject(row));
            } else {
                line.push(value(row, dimension));
            }
        }
        line.extend(cells(&row.tally));
        if detail {
            line.push(evidence_cell(&row.evidence));
        }
        table.push(line);
    }
    blank_repeated_leads(&mut table[1..], leading);
    let mut total = vec!["Total".to_owned()];
    total.extend(std::iter::repeat_n(
        String::new(),
        leading.saturating_sub(1),
    ));
    total.extend(cells(&usage.totals.rows));
    if detail {
        total.push(evidence_cell(&usage.totals.evidence));
    }
    table.push(total);
    let lines = aligned("", &table, &right);
    out.push_str(&lines[0]);
    out.push('\n');
    for (row, line) in usage.rows.iter().zip(&lines[1..]) {
        out.push_str(line);
        out.push('\n');
        for explained in &row.explain {
            out.push_str(&render_explained(explained));
        }
    }
    out.push_str(&lines[lines.len() - 1]);
    out.push('\n');
    let sessions_figures = {
        let tally = &usage.totals.sessions;
        let mut text = format!("{} tokens", tokens(tally));
        if priced {
            text.push_str(&format!(
                ", {} at API list price",
                price(tally.list_price_estimate.as_ref())
            ));
        }
        text
    };
    if detail {
        render_change_parts(&mut out, usage, &cells, &figures[..figure_count]);
        out.push_str(&format!(
            "All sessions: {} requests, {sessions_figures}\n",
            usage.totals.sessions.requests
        ));
        let mut table = vec![vec![
            "SESSION".to_owned(),
            "AGENT".to_owned(),
            "WHOLE REQUESTS".to_owned(),
            "IN THE TOTAL".to_owned(),
            "PLACED BY".to_owned(),
        ]];
        for session in &usage.sessions {
            let placed = match session.placement {
                agent_tapes_core::change_attribution::Placement::Evidence => {
                    format!("evidence {}", session.evidence_files.join(", "))
                }
                placement => serde_kebab(&placement),
            };
            table.push(vec![
                format!("{}:{}", session.harness, session.id),
                session.agent.clone(),
                session.whole.requests.to_string(),
                session.rows.requests.to_string(),
                placed,
            ]);
        }
        let lines = aligned("  ", &table, &[false, false, true, true, false]);
        out.push_str(&lines[0]);
        out.push('\n');
        for (session, line) in usage.sessions.iter().zip(&lines[1..]) {
            out.push_str(line);
            out.push('\n');
            for note in &session.notes {
                out.push_str(&format!("    note: {note}\n"));
            }
        }
        if let Some(evidence) = &usage.evidence {
            render_change_evidence(&mut out, evidence);
        }
    } else {
        let mut outside = Vec::new();
        let unselected = match usage.unselected.len() {
            1 => "1 unselected commit".to_owned(),
            count => format!("{count} unselected commits"),
        };
        for (name, tally) in [
            ("uncommitted", &usage.totals.uncommitted),
            (unselected.as_str(), &usage.totals.unselected),
            ("unattributed", &usage.totals.unattributed),
            ("labelled work", &usage.totals.labelled),
        ] {
            if tally.requests == 0 && total_tokens(tally).unwrap_or(0) == 0 {
                continue;
            }
            let mut part = format!("{name} {}", tokens(tally));
            if priced {
                part.push_str(&format!(" ({})", price(tally.list_price_estimate.as_ref())));
            }
            outside.push(part);
        }
        if outside.is_empty() {
            outside.push("none".to_owned());
        }
        out.push_str(&format!("Outside the selection: {}\n", outside.join(", ")));
        out.push_str(&format!(
            "All {}: {sessions_figures}\n",
            counted(usage.sessions.len(), "session")
        ));
    }
    for reasons in incomplete.borrow().iter() {
        out.push_str(&format!("* incomplete: {reasons}\n"));
    }
    for note in &usage.notes {
        out.push_str(&format!("Note: {note}\n"));
    }
    if !detail {
        let mut left = Vec::new();
        if !usage.unselected.is_empty() {
            left.push("each unselected commit");
        }
        if usage.rows.iter().any(|row| !row.evidence.is_empty()) {
            left.push("the evidence behind each row");
        }
        if !usage.uncommitted.is_empty() {
            left.push("the uncommitted places");
        }
        if !usage.unattributed.is_empty() {
            left.push("the unattributed reasons");
        }
        if !usage.labelled.is_empty() {
            left.push("each labelled work");
        }
        if !usage.totals.rows.unexplained.is_empty() {
            left.push("the unexplained parts");
        }
        if !usage.sessions.is_empty() {
            left.push("the sessions");
        }
        if usage.evidence.is_some() {
            left.push("the evidence files");
        }
        if let Some((last, rest)) = left.split_last() {
            let named = if rest.is_empty() {
                (*last).to_owned()
            } else {
                format!("{} and {last}", rest.join(", "))
            };
            out.push_str(&format!("--detail adds {named}.\n"));
        }
    }
    if !priced {
        out.push_str("No price table; tapes prices update fetches one.\n");
    }
    out
}

/// A detailed change view's parts apart from its rows: unexplained parts
/// of recorded totals, uncommitted work by place, unattributed work by
/// reason, the unselected commits and labelled work.
fn render_change_parts(
    out: &mut String,
    usage: &agent_tapes_core::change_usage::ChangeUsage,
    cells: &dyn Fn(&agent_tapes_core::change_usage::Tally) -> Vec<String>,
    figures: &[&str],
) {
    let short = |sha: &str| sha.chars().take(10).collect::<String>();
    let section =
        |out: &mut String,
         label: &str,
         parts: Vec<(String, &agent_tapes_core::change_usage::Tally, Vec<String>)>| {
            if parts.is_empty() {
                return;
            }
            out.push_str(label);
            out.push('\n');
            let mut table = vec![std::iter::once(String::new())
                .chain(figures.iter().map(|name| (*name).to_owned()))
                .collect::<Vec<_>>()];
            let mut right = vec![false];
            right.extend(figures.iter().map(|_| true));
            for (name, tally, _) in &parts {
                table.push(std::iter::once(name.clone()).chain(cells(tally)).collect());
            }
            let lines = aligned("  ", &table, &right);
            out.push_str(&lines[0]);
            out.push('\n');
            for ((_, _, explain), line) in parts.iter().zip(&lines[1..]) {
                out.push_str(line);
                out.push('\n');
                for explained in explain {
                    out.push_str(explained);
                }
            }
        };
    if !usage.totals.rows.unexplained.is_empty() {
        out.push_str("Unexplained parts of recorded totals, apart from the tokens above:\n");
        for model in &usage.totals.rows.unexplained {
            let tokens = &model.tokens;
            out.push_str(&format!(
                "  {}:{} input {}, output {}, cache read {}, cache write {}\n",
                model.harness,
                model.model,
                tokens.input.unwrap_or(0),
                tokens.output.unwrap_or(0),
                tokens.cache_read.unwrap_or(0),
                tokens.cache_write.unwrap_or(0)
            ));
        }
    }
    let explained = |explain: &[agent_tapes_core::change_usage::Explained]| {
        explain.iter().map(render_explained).collect::<Vec<_>>()
    };
    section(
        out,
        "Uncommitted (after each session's last commit):",
        usage
            .uncommitted
            .iter()
            .map(|bucket| {
                let place = match &bucket.branch {
                    Some(branch) => format!("{} ({branch})", bucket.worktree.display()),
                    None => bucket.worktree.display().to_string(),
                };
                (place, &bucket.tally, explained(&bucket.explain))
            })
            .collect(),
    );
    section(
        out,
        "Unattributed:",
        usage
            .unattributed
            .iter()
            .map(|part| {
                let reason = if part.excluded_tiers.is_empty() {
                    part.reason.as_str().to_owned()
                } else {
                    let excluded: Vec<&str> = part
                        .excluded_tiers
                        .iter()
                        .map(|tier| tier.as_str())
                        .collect();
                    format!("{} ({})", part.reason.as_str(), excluded.join(", "))
                };
                (reason, &part.tally, Vec::new())
            })
            .collect(),
    );
    section(
        out,
        "Unselected commits (these sessions' shares of other commits):",
        usage
            .unselected
            .iter()
            .map(|commit| {
                (
                    format!(
                        "{} {}",
                        short(&commit.commit),
                        commit.subject.as_deref().unwrap_or_default()
                    )
                    .trim_end()
                    .to_owned(),
                    &commit.tally,
                    Vec::new(),
                )
            })
            .collect(),
    );
    section(
        out,
        "Labelled work (named by evidence, no commit in the repository):",
        usage
            .labelled
            .iter()
            .map(|work| {
                let name = match (&work.work.label, work.work.commits.as_slice()) {
                    (Some(label), _) => label.clone(),
                    (None, commits) => commits
                        .iter()
                        .map(|sha| short(sha))
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                (name, &work.tally, explained(&work.explain))
            })
            .collect(),
    );
}

/// The evidence files a change view read and what their records did.
fn render_change_evidence(
    out: &mut String,
    evidence: &agent_tapes_core::change_usage::EvidenceView,
) {
    out.push_str(&format!(
        "Evidence{}: {} files from {}; {} sessions placed by records, {} by inheriting from one, \
         {} looked up by id, {} unresolved, {} conflicts, {} disagreements\n",
        if evidence.only { " only" } else { "" },
        evidence.files.len(),
        evidence.producers.join(", "),
        evidence.placed,
        evidence.inherited,
        evidence.looked_up,
        evidence.unresolved.len(),
        evidence.conflicts.len(),
        evidence.disagreements.len()
    ));
    for file in &evidence.files {
        let report = &file.report;
        let mut line = format!(
            "  {} ({}): bindings {} placed of {}, events {} placed of {}, lineage {}",
            report.path,
            report.producer,
            file.placed.binding,
            report.binding.used,
            file.placed.event,
            report.event.used,
            report.lineage.used
        );
        if !report.malformed.is_empty() {
            line.push_str(&format!(", {} malformed", report.malformed.len()));
        }
        if let Some(truncated) = &report.truncated {
            line.push_str(&format!(", read stopped at line {}", truncated.line));
        }
        out.push_str(&line);
        out.push('\n');
    }
    for unresolved in &evidence.unresolved {
        out.push_str(&format!(
            "  unresolved {}:{} ({}), named by {}\n",
            unresolved.session.harness,
            unresolved.session.id,
            serde_kebab(&unresolved.reason),
            unresolved.files.join(", ")
        ));
    }
    for conflict in &evidence.conflicts {
        out.push_str(&format!(
            "  conflict: {}:{} created {}, which no record in {} binds it to\n",
            conflict.session.harness,
            conflict.session.id,
            conflict.commit.chars().take(10).collect::<String>(),
            conflict.files.join(", ")
        ));
    }
    for disagreement in &evidence.disagreements {
        let sets: Vec<String> = disagreement
            .sets
            .iter()
            .map(|set| {
                format!(
                    "{} in {}",
                    set.commits
                        .iter()
                        .map(|sha| sha.chars().take(10).collect::<String>())
                        .collect::<Vec<_>>()
                        .join("+"),
                    set.files.join(", ")
                )
            })
            .collect();
        out.push_str(&format!(
            "  disagreement on {}: {}\n",
            disagreement.label,
            sets.join("; ")
        ));
    }
}

fn render_explained(explained: &agent_tapes_core::change_usage::Explained) -> String {
    let evidence = &explained.evidence;
    let at = human_timestamp(evidence.at);
    let mut text = format!(
        "  evidence {}:{} {} {} at {at}",
        explained.session.harness,
        explained.session.id,
        serde_kebab(&evidence.kind),
        evidence.tier.as_str()
    );
    if let Some(to) = evidence.to {
        text.push_str(&format!(" to {}", human_timestamp(to)));
    }
    let named: Vec<String> = evidence
        .work
        .iter()
        .map(|work| match work {
            agent_tapes_core::change_attribution::Work::Commit { sha } => {
                sha.chars().take(10).collect()
            }
            agent_tapes_core::change_attribution::Work::Uncommitted { worktree, branch } => {
                match branch {
                    Some(branch) => format!("uncommitted {} ({branch})", worktree.display()),
                    None => format!("uncommitted {}", worktree.display()),
                }
            }
        })
        .collect();
    if !named.is_empty() {
        text.push_str(&format!(" naming {}", named.join(", ")));
    }
    if let Some(record) = evidence
        .record
        .as_ref()
        .filter(|record| !record.unheld.is_empty())
    {
        let unheld: Vec<String> = record
            .unheld
            .iter()
            .map(|sha| sha.chars().take(10).collect())
            .collect();
        text.push_str(&format!(
            " and, outside the repository, {}",
            unheld.join(", ")
        ));
    }
    if let Some(via) = evidence.via {
        text.push_str(&format!(" via {}", serde_kebab(&via)));
    }
    if let Some(observed) = &evidence.observed {
        text.push_str(&format!(" (recorded as {observed})"));
    }
    if let Some(record) = &evidence.record {
        if record.whole_session {
            text.push_str(" for the whole session");
        }
        if let Some(label) = &record.label {
            text.push_str(&format!(" work {label}"));
        }
        if let Some(role) = &record.role {
            text.push_str(&format!(" role {role}"));
        }
        text.push_str(&format!(" from {} ({})", record.file, record.producer));
    }
    text.push('\n');
    text
}

pub(crate) fn render_family(family: &agent_tapes_core::family::FamilyUsage) -> String {
    let priced = family
        .agents
        .iter()
        .map(|agent| &agent.usage)
        .chain(family.sessions.iter().map(|session| &session.usage))
        .chain(std::iter::once(&family.totals))
        .any(|tally| tally.list_price_estimate.is_some() || !tally.list_price_withheld.is_empty());
    let cells = |tally: &UsageTally| {
        let mut cells = tally_cells(tally);
        if priced {
            cells.push(estimate_cell(tally));
        }
        cells
    };
    let header = |first: &str| {
        let mut out = format!(
            "{first}\tSESSIONS\tINPUT\tOUTPUT\tREASONING\tCACHE READ\tCACHE WRITE\tDISJOINT TOTAL\t\
             COST\tCOVERAGE (RECORDED/SUMMED/WINDOW/SINCE-RESET/NONE)"
        );
        out.push_str(if priced {
            "\tLIST-PRICE ESTIMATE\n"
        } else {
            "\n"
        });
        out
    };
    let mut out = format!(
        "Family of {}:{} ({} members)\n",
        family.root.harness,
        family.root.id,
        family.sessions.len()
    );
    out.push_str(&header("AGENT\tROLE"));
    for agent in &family.agents {
        let mut row = vec![agent.agent.clone(), serde_kebab(&agent.role)];
        row.extend(cells(&agent.usage));
        out.push_str(&row.join("\t"));
        out.push('\n');
    }
    let mut total = vec!["TOTAL".to_owned(), String::new()];
    total.extend(cells(&family.totals));
    out.push_str(&total.join("\t"));
    out.push('\n');
    out.push_str(&header("SESSION\tROLE\tAGENT\tLINK"));
    for session in &family.sessions {
        let mut row = vec![
            format!("{}:{}", session.harness, session.id),
            serde_kebab(&session.role),
            session.agent.clone(),
            serde_kebab(&session.link),
        ];
        row.extend(cells(&session.usage));
        out.push_str(&row.join("\t"));
        out.push('\n');
        if let Some(link) = &session.evidence {
            out.push_str(&format!(
                "  linked by {} ({}, {}){}{}\n",
                link.file,
                link.producer,
                serde_kebab(&link.tier),
                link.label
                    .as_ref()
                    .map(|label| format!(", label {label}"))
                    .unwrap_or_default(),
                link.subject
                    .as_ref()
                    .map(|subject| format!(", subject {subject}"))
                    .unwrap_or_default()
            ));
        }
        if session.shared_requests > 0 {
            out.push_str(&format!(
                "  {} requests also recorded in an earlier member's recording are counted there only\n",
                session.shared_requests
            ));
        }
    }
    if let Some(disjoint) = &family.totals.disjoint {
        out.push_str(&render_disjoint_sum(disjoint));
    }
    if let Some(coverage) = &family.totals.cost_coverage {
        out.push_str(&format!(
            "Cost coverage: {}\n",
            render_cost_coverage(coverage)
        ));
    }
    if let Some(estimate) = &family.totals.list_price_estimate {
        out.push_str(&format!("Total {}", render_estimate_lines("", estimate)));
    }
    if let Some(unexplained) = &family.totals.unexplained {
        out.push_str(&render_unexplained("Total ", unexplained));
    }
    if !family.totals.list_price_withheld.is_empty() {
        out.push_str(&format!(
            "List-price estimate withheld: {}\n",
            family
                .totals
                .list_price_withheld
                .iter()
                .map(serde_kebab)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if family.totals.mixed_accounting {
        out.push_str(
            "Mixed accounting: total counters are omitted; compatible partitions follow.\n",
        );
    }
    if let Some(priced) = &family.priced_across_bases {
        let range = if priced.at_least == priced.at_most {
            format!("{:.4}", priced.at_least)
        } else {
            format!("{:.4}-{:.4}", priced.at_least, priced.at_most)
        };
        out.push_str(&format!(
            "List-price estimate across {} accounting partitions: {range} {}{}\n",
            priced.partitions,
            priced.currency,
            if priced.unpriced_partitions > 0 {
                format!(
                    " (at least; {} partitions carry no estimate)",
                    priced.unpriced_partitions
                )
            } else {
                String::new()
            }
        ));
    }
    render_identity_bounds(&mut out, &family.totals);
    for partition in &family.partitions {
        out.push_str(&format!(
            "Accounting partition {} ({}): {} sessions; {}\n",
            partition.harness,
            partition
                .accounting
                .as_ref()
                .map(render_accounting)
                .unwrap_or_else(|| "no accounting".to_owned()),
            partition.tally.sessions,
            cells(&partition.tally).join(" | ")
        ));
        render_identity_bounds(&mut out, &partition.tally);
    }
    for member in &family.withheld {
        out.push_str(&format!(
            "Withheld: {}:{} ({}): {}\n",
            member.harness,
            member.id,
            serde_kebab(&member.role),
            serde_kebab(&member.reason)
        ));
    }
    for continuation in &family.continuations {
        out.push_str(&format!(
            "Continuation of {}:{}: {}{}; {} recordings read, {} bytes\n",
            continuation.session.harness,
            continuation.session.id,
            serde_kebab(&continuation.status),
            continuation
                .from
                .as_ref()
                .map(|from| format!(" from {}:{}", from.harness, from.id))
                .unwrap_or_default(),
            continuation.recordings_examined,
            continuation.bytes_examined
        ));
    }
    let search = &family.search;
    out.push_str(&format!(
        "Search for launched sessions: {} listed since {}, {} opened for a marker, {} began outside \
         every member's interval{}; {}\n",
        search.candidates_listed,
        search
            .since
            .map_or_else(|| "-".to_owned(), |since| since.to_rfc3339()),
        search.candidates_examined,
        search.outside_interval,
        if search.untimed > 0 {
            format!(", {} with no recorded start", search.untimed)
        } else {
            String::new()
        },
        if search.complete {
            "complete".to_owned()
        } else {
            format!(
                "incomplete ({})",
                search
                    .incomplete
                    .iter()
                    .map(serde_kebab_tag)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    ));
    for unreadable in &search.unreadable {
        out.push_str(&format!(
            "Unreadable opening: {}:{}\n",
            unreadable.harness, unreadable.id
        ));
    }
    for unavailable in &search.unavailable {
        out.push_str(&format!("Unavailable: {unavailable}\n"));
    }
    if let Some(evidence) = &family.evidence {
        render_family_evidence(&mut out, evidence);
    }
    out
}

/// The evidence files a family read, what their records did, the children
/// that could not be found and the sessions with conflicting claims.
fn render_family_evidence(out: &mut String, evidence: &agent_tapes_core::family::EvidenceUse) {
    out.push_str(&format!(
        "Evidence: {} files, {} children looked up by id, {} unresolved, {} conflicts\n",
        evidence.files.len(),
        evidence.looked_up,
        evidence.unresolved.len(),
        evidence.conflicts.len()
    ));
    for file in &evidence.files {
        let report = &file.report;
        out.push_str(&format!(
            "  {} ({}): lineage {} read, {} used; binding {} read, {} used, not yet used; {} malformed; \
             {} duplicates; adopted {}, agreed {}, conflicting {}, unresolved {}, not applied {}\n",
            report.path,
            report.producer,
            report.lineage.read,
            report.lineage.used,
            report.binding.read,
            report.binding.used,
            report.malformed.len(),
            report.duplicates,
            file.adopted,
            file.agreed,
            file.conflicting,
            file.unresolved,
            file.not_applied
        ));
        for line in &report.malformed {
            out.push_str(&format!(
                "    line {}: malformed ({})\n",
                line.line,
                serde_kebab(&line.reason)
            ));
        }
        for (kind, count) in &report.unknown_kinds {
            out.push_str(&format!("    {count} records of unknown kind {kind:?}\n"));
        }
        if let Some(truncated) = &report.truncated {
            out.push_str(&format!(
                "    read stopped at line {}: {}\n",
                truncated.line,
                serde_kebab(&truncated.reason)
            ));
        }
    }
    for child in &evidence.unresolved {
        out.push_str(&format!(
            "Unresolved: {}:{} launched by {}:{} ({}, {}): {}\n",
            child.child.harness,
            child.child.id,
            child.parent.harness,
            child.parent.id,
            child.file,
            child.producer,
            serde_kebab(&child.reason)
        ));
    }
    for conflict in &evidence.conflicts {
        out.push_str(&format!(
            "Conflict: {}:{} counted {}\n",
            conflict.session.harness,
            conflict.session.id,
            conflict.placed_under.as_ref().map_or_else(
                || "nowhere (not a member)".to_owned(),
                |parent| format!("under {}:{}", parent.harness, parent.id)
            )
        ));
        for claim in &conflict.claims {
            let source = match &claim.source {
                agent_tapes_core::family::ClaimSource::Recording { link } => {
                    format!("its recording ({})", serde_kebab(link))
                }
                agent_tapes_core::family::ClaimSource::Evidence {
                    file,
                    producer,
                    tier,
                } => format!("{file} ({producer}, {})", serde_kebab(tier)),
            };
            out.push_str(&format!(
                "  names {}:{} by {source}\n",
                claim.parent.harness, claim.parent.id
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    // Claim: token counts read exact below a thousand and with one decimal
    // above, a value rounding up to a thousand of a unit taking the next.
    // Rejects `1000.0K` for 999,950 and a decimal on counts below 1,000.
    #[test]
    fn compact_tokens_round_into_the_next_unit() {
        for (tokens, text) in [
            (999, "999"),
            (1_000, "1.0K"),
            (999_949, "999.9K"),
            (999_950, "1.0M"),
            (21_345_678, "21.3M"),
        ] {
            assert_eq!(super::compact_tokens(tokens), text, "{tokens}");
        }
    }

    // Claim: a price reads as money in its currency, a bound as a range, a
    // positive amount below a cent as `<$0.01`, and an incomplete estimate
    // carries `*` with its reasons. Rejects a zero-looking price for a
    // positive amount and an incomplete estimate shown as complete.
    #[test]
    fn compact_price_names_currency_bounds_and_incompleteness() {
        let estimate = |currency: &str, amount, at_least, at_most, incomplete: bool| {
            super::ListPriceEstimate {
                kind: "list-price-estimate",
                currency: currency.to_owned(),
                amount,
                at_least,
                at_most,
                schema: "tapes-price-table/1",
                models: Vec::new(),
                billing: Vec::new(),
                measurement_completeness: if incomplete {
                    serde_json::from_value(serde_json::json!({"output": ["missing-price"]}))
                        .unwrap()
                } else {
                    Default::default()
                },
            }
        };
        let price = |estimate| super::compact_price(&estimate);
        assert_eq!(
            price(estimate("USD", Some(12.414), None, None, false)),
            ("$12.41".to_owned(), None)
        );
        assert_eq!(
            price(estimate("EUR", Some(12.41), None, None, false)),
            ("12.41 EUR".to_owned(), None)
        );
        assert_eq!(
            price(estimate("USD", None, Some(4.1), Some(5.8), false)),
            ("$4.10–$5.80".to_owned(), None)
        );
        assert_eq!(
            price(estimate("USD", Some(0.004), None, None, false)).0,
            "<$0.01"
        );
        let (text, reasons) = price(estimate("USD", Some(1.0), None, None, true));
        assert_eq!(text, "$1.00*");
        assert!(reasons.unwrap().contains("output"));
    }
}
