//! Handlers for `stats` and `usage` (including change-usage views).

use std::path::PathBuf;

use agent_tapes_core::span::{Instant, SpanBounds};
use agent_tapes_core::stats_summary::SessionRead;
use agent_tapes_core::usage::UsageOptions;
use agent_tapes_core::window::{QuotaAt, WindowBounds};
use agent_tapes_core::WindowAsk;
use anyhow::{anyhow, Result};
use clap::ValueEnum;

use crate::cli::{
    grouping, parse_event_keys, parse_series, price_table, refuse_full_supplied,
    validate_price_table, ByArg, ChangeAsk, ForecastPlan, PriceArgs, QuotaArg, ReadArgs,
    SessionQueryArgs,
};
use crate::render::change_usage::{change_usage_json, render_change_usage, render_family};
use crate::render::usage::{
    render_allowance_rates, render_forecast, render_usage, render_usage_summary, render_window,
};
use crate::render::views::{print_stats_summary, render_stats};
use crate::render::{
    print_diagnostics, print_json, print_json_with_selection_warnings, print_selection_warnings,
    print_unplaced_note, serde_kebab,
};

pub(crate) fn stats(
    query: SessionQueryArgs,
    read: ReadArgs,
    prices: PriceArgs,
    full: bool,
    idle: i64,
    json: bool,
) -> Result<()> {
    query.validate_input()?;
    read.refuse_supplied(&query.input)?;
    if full {
        refuse_full_supplied(&query.input)?;
    }
    let installed_backends = (!query.input.supplied())
        .then(|| {
            if full {
                query.input.backends()
            } else {
                read.backends(&query.input)
            }
        })
        .transpose()?;
    let latest_warnings = installed_backends.as_deref().map_or_else(
        || Ok(Vec::new()),
        |backends| query.latest_warnings(backends),
    )?;
    print_selection_warnings(&latest_warnings);
    if let Some(one) = query.single() {
        let prices = prices.table()?;
        let prices = prices.as_ref();
        let stats = if full {
            agent_tapes_core::stats_full_priced_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                one,
                idle,
                prices,
            )?
        } else if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::stats_priced_with_backends(&backends, one, idle, prices)?
        } else {
            agent_tapes_core::stats_priced_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                one,
                idle,
                prices,
            )?
        };
        if json {
            print_json_with_selection_warnings(&stats, &query.input, &latest_warnings)?;
        } else {
            print!("{}", render_stats(&stats));
        }
    } else {
        // A selection's summary carries no cost to price, but a table the
        // caller named that cannot be read still refuses.
        prices.validate()?;
        if !query.has_set_selection() {
            return Err(anyhow!(
                "stats needs a session ID, --latest, or an explicit selection such as --here"
            ));
        }
        let summary = if full {
            agent_tapes_core::stats_summary::with_backends_and_idle(
                installed_backends.as_deref().expect("installed backends"),
                &query.set(),
                SessionRead::Whole,
                idle,
            )?
        } else if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::stats_summary::with_backends_and_idle(
                &backends,
                &query.set(),
                SessionRead::Bounded,
                idle,
            )?
        } else {
            agent_tapes_core::stats_summary::with_backends_and_idle(
                installed_backends.as_deref().expect("installed backends"),
                &query.set(),
                SessionRead::Bounded,
                idle,
            )?
        };
        if json {
            print_json(&summary, &query.input)?;
        } else {
            print_stats_summary(&summary);
            print_unplaced_note(summary.unplaced.as_ref(), summary.scanned);
        }
        if summary.read == 0 && !summary.failed.is_empty() {
            return Err(anyhow!("no selected session could be read"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn usage(
    query: SessionQueryArgs,
    read: ReadArgs,
    by: Vec<ByArg>,
    full: bool,
    series: Option<Option<usize>>,
    reconcile: bool,
    family: bool,
    continuations: bool,
    evidence: Vec<PathBuf>,
    event_keys: Option<Option<usize>>,
    from: Option<Instant>,
    to: Option<Instant>,
    requests: Option<SpanBounds>,
    prices: Option<PathBuf>,
    offline: bool,
    window: Option<WindowBounds>,
    quota_window: Option<QuotaAt>,
    quota: QuotaArg,
    allowance_rates: bool,
    forecast: Option<ForecastPlan>,
    concurrency: Option<u64>,
    change: ChangeAsk,
    json: bool,
) -> Result<()> {
    query.validate_input()?;
    // A forecast and allowance rates over a selection price nothing,
    // but a table the caller named that cannot be read still refuses.
    let unpriced =
        !change.asked(&by) && query.single().is_none() && (forecast.is_some() || allowance_rates);
    let prices = if unpriced {
        validate_price_table(prices.as_deref())?;
        None
    } else {
        price_table(prices.as_deref(), offline)?
    };
    let prices = prices.as_ref();
    read.refuse_supplied(&query.input)?;
    if change.asked(&by) {
        let refused = [
            ("--family", family),
            ("--quota-window", quota_window.is_some()),
            ("--allowance-rates", allowance_rates),
            ("--forecast", forecast.is_some()),
            ("--from", from.is_some()),
            ("--to", to.is_some()),
            ("--requests", requests.is_some()),
            ("--full", full),
            ("--series", series.is_some()),
            ("--reconcile", reconcile),
            ("--event-keys", event_keys.is_some()),
        ];
        return usage_change(
            &query, &read, &by, change, &refused, window, prices, &evidence, json,
        );
    }
    if !evidence.is_empty() && !family {
        return Err(anyhow!(
            "--evidence names evidence for --family, or for a change view (--commit, \
             --range, --branch, --commits-from, `<SESSION> --by commit` or `--window \
             FROM..TO --by commit`)"
        ));
    }
    if !by.is_empty() && query.single().is_some() {
        return Err(anyhow!(
            "--by groups a selection of sessions, and one session is not grouped; \
             `<SESSION> --by commit` divides one session across a repository's commits"
        ));
    }
    let span =
        requests.or((from.is_some() || to.is_some()).then_some(SpanBounds::Time { from, to }));
    if span.is_some() {
        if query.single().is_none() {
            return Err(anyhow!(
                "--from, --to and --requests answer a span of one session; name a \
                 session id, --latest, or --title"
            ));
        }
        refuse_full_supplied(&query.input)?;
    }
    let series = parse_series(series)?;
    let event_keys = parse_event_keys(event_keys)?;
    if event_keys.is_some() && query.input.supplied() {
        return Err(anyhow!(
            "--event-keys is available only for installed recording sessions"
        ));
    }
    if event_keys.is_some() && query.single().is_none() {
        return Err(anyhow!(
            "--event-keys answers one installed session; name a session id, --latest, or --title"
        ));
    }
    if series.is_some() && query.input.supplied() {
        return Err(anyhow!(
            "--series is available only for installed recording sessions"
        ));
    }
    if series.is_some() && query.single().is_none() {
        return Err(anyhow!(
            "--series answers one installed session; name a session id, --latest, or --title"
        ));
    }
    if reconcile && (query.input.supplied() || query.single().is_none()) {
        return Err(anyhow!(
            "--reconcile answers one installed session; name a session id, --latest, or \
             --title"
        ));
    }
    if family {
        let Some(one) = query.single() else {
            return Err(anyhow!(
                "--family answers one installed session; name a session id, --latest, or \
                 --title"
            ));
        };
        if query.input.supplied() {
            return Err(anyhow!(
                "--family reads installed recordings whole; a supplied input refuses it"
            ));
        }
        let evidence = if evidence.is_empty() {
            None
        } else {
            Some(agent_tapes_core::attribution_evidence::read_paths(
                &evidence,
            )?)
        };
        let backends = query.input.backends()?;
        let latest_warnings = query.latest_warnings(&backends)?;
        print_selection_warnings(&latest_warnings);
        let family = agent_tapes_core::family::family_usage_with_evidence(
            &backends,
            one,
            agent_tapes_core::family::FamilyOptions {
                continuations,
                prices,
            },
            evidence.as_deref(),
        )?;
        if json {
            print_json_with_selection_warnings(&family, &query.input, &latest_warnings)?;
        } else {
            print!("{}", render_family(&family));
        }
        return Ok(());
    }
    if full {
        refuse_full_supplied(&query.input)?;
    }
    let installed_backends = (!query.input.supplied())
        .then(|| {
            if full {
                query.input.backends()
            } else {
                read.backends(&query.input)
            }
        })
        .transpose()?;
    let latest_warnings = installed_backends.as_deref().map_or_else(
        || Ok(Vec::new()),
        |backends| query.latest_warnings(backends),
    )?;
    print_selection_warnings(&latest_warnings);
    if let Some(one) = query.single() {
        let usage = if let Some(span) = span {
            agent_tapes_core::usage_spans_with_backends(&query.input.backends()?, one, &[span])?
                .spans
                .remove(0)
        } else if full {
            if series.is_some() || reconcile || event_keys.is_some() {
                agent_tapes_core::usage_with_options_with_backends(
                    installed_backends.as_deref().expect("installed backends"),
                    one,
                    UsageOptions {
                        full: true,
                        series,
                        reconcile,
                        event_keys,
                    },
                )?
            } else {
                agent_tapes_core::usage_full_with_backends(
                    installed_backends.as_deref().expect("installed backends"),
                    one,
                )?
            }
        } else if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::usage_with_backends(&backends, one)?
        } else if series.is_some() || reconcile || event_keys.is_some() {
            agent_tapes_core::usage_with_options_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                one,
                UsageOptions {
                    full: false,
                    series,
                    reconcile,
                    event_keys,
                },
            )?
        } else {
            agent_tapes_core::usage_with_backends(
                installed_backends.as_deref().expect("installed backends"),
                one,
            )?
        };
        let mut usage = usage;
        if let Some(table) = prices {
            agent_tapes_core::pricing::price_view(&mut usage, table);
        }
        if json {
            print_json_with_selection_warnings(&usage, &query.input, &latest_warnings)?;
        } else {
            print!("{}", render_usage(&usage));
        }
    } else {
        if full {
            return Err(anyhow!(
                "--full reads one session's whole recording: name a session id or pass \
                 --latest"
            ));
        }
        let selected = query.has_set_selection() || !by.is_empty();
        if !selected {
            return Err(anyhow!(
                "usage answers one session or a selection of them: name a session id, \
                 pass --latest, or select a set with --here, --project <path>, --global, \
                 or a listing filter"
            ));
        }
        query.validate_window()?;
        query.describe_search();
        let by = grouping(&by);
        let ask = window
            .map(WindowAsk::Bounds)
            .or(quota_window.map(|at| WindowAsk::Quota {
                quota: quota.into(),
                at,
            }));
        if let Some(ForecastPlan(plan)) = &forecast {
            if query.input.supplied() {
                return Err(anyhow!(
                    "--forecast reads installed recordings whole; a supplied input refuses it"
                ));
            }
            let mut selection = query.set();
            let lookback = window.unwrap_or(WindowBounds {
                from: selection.filters.since,
                to: selection.filters.until,
            });
            selection.filters.until = None;
            let forecast = agent_tapes_core::allowance_forecast_with_backends(
                &query.input.backends()?,
                &selection,
                lookback,
                quota.into(),
                plan,
                concurrency.map(|lanes| lanes as usize),
            )?;
            if json {
                print_json(&forecast, &query.input)?;
            } else {
                print!("{}", render_forecast(&forecast));
            }
            return Ok(());
        }
        if allowance_rates {
            if query.input.supplied() {
                return Err(anyhow!(
                    "--allowance-rates reads installed recordings whole; a supplied input refuses it"
                ));
            }
            let mut selection = query.set();
            let lookback = window.unwrap_or(WindowBounds {
                from: selection.filters.since,
                to: selection.filters.until,
            });
            if lookback.from.is_none() {
                return Err(anyhow!(
                    "--allowance-rates needs a lookback: --window FROM..TO or --since"
                ));
            }
            // The lookback cuts consumption at its edges; a session
            // that ran past its end still has requests inside it.
            selection.filters.until = None;
            let rates = agent_tapes_core::allowance_rates_with_backends(
                &query.input.backends()?,
                &selection,
                &by,
                lookback,
                quota.into(),
            )?;
            if json {
                print_json(&rates, &query.input)?;
            } else {
                print!("{}", render_allowance_rates(&rates, &by));
            }
            return Ok(());
        }
        let summary = if let Some(ask) = ask {
            if query.input.supplied() {
                return Err(anyhow!(
                    "--window and --quota-window read installed recordings whole; a supplied input refuses them"
                ));
            }
            agent_tapes_core::usage_window_with_backends(
                &query.input.backends()?,
                &query.set(),
                &by,
                ask,
                prices,
            )?
        } else if query.input.supplied() {
            let backends = query.input.backends()?;
            agent_tapes_core::usage_summary_priced(&backends, &query.set(), &by, prices)?
        } else {
            agent_tapes_core::usage_summary_priced(
                installed_backends.as_deref().expect("installed backends"),
                &query.set(),
                &by,
                prices,
            )?
        };
        if json {
            print_json(&summary, &query.input)?;
        } else {
            if let Some(window) = &summary.window {
                print!("{}", render_window(window));
            }
            print!("{}", render_usage_summary(&summary, &by));
            print_diagnostics(
                summary.scan_truncated,
                summary.scanned,
                &summary.unreadable,
                &summary.unsearched,
                &summary.partial_search,
                &summary.unavailable,
            );
            print_unplaced_note(summary.unplaced.as_ref(), summary.scanned);
        }
    }
    Ok(())
}

/// Answer a change view, refusing what does not combine with one.
#[allow(clippy::too_many_arguments)]
fn usage_change(
    query: &SessionQueryArgs,
    read: &ReadArgs,
    by: &[ByArg],
    change: ChangeAsk,
    refused: &[(&str, bool)],
    window: Option<WindowBounds>,
    prices: Option<&agent_tapes_core::pricing::PriceTable>,
    evidence: &[PathBuf],
    json: bool,
) -> Result<()> {
    use agent_tapes_core::change_usage::{change_usage, ChangeSelection, Request};
    let mut dimensions = Vec::new();
    for by in by {
        let Some(dimension) = by.change() else {
            return Err(anyhow!(
                "--by {} groups a summary of sessions; a change view groups its rows by commit, \
                 merge, agent, role, tier and session",
                serde_kebab(
                    &by.to_possible_value()
                        .map(|value| value.get_name().to_owned())
                )
            ));
        };
        if !dimensions.contains(&dimension) {
            dimensions.push(dimension);
        }
    }
    for (flag, present) in refused {
        if *present {
            return Err(anyhow!(
                "{flag} does not combine with a change view, which divides consumption among \
                 commits; drop {flag}, or drop the change view's flags"
            ));
        }
    }
    if query.scope.global {
        return Err(anyhow!(
            "a change view reads one repository: the one holding the current directory, or the \
             one --project <PATH> names; --global refuses it"
        ));
    }
    if query.input.supplied() {
        return Err(anyhow!(
            "a change view reads installed recordings whole; a supplied input refuses it"
        ));
    }
    if read.read_bytes.is_some() {
        return Err(anyhow!(
            "a change view reads recordings whole; --read-bytes refuses it"
        ));
    }
    for (flag, present) in [
        ("--harness", query.harness.is_some()),
        ("--limit", query.limit.is_some()),
        ("--model", query.model.is_some()),
        ("--launch", query.launch.is_some()),
        ("--directory", query.directory.is_some()),
        ("--since", query.since.is_some()),
        ("--until", query.until.is_some()),
        ("--sort", query.sort.is_some()),
        ("--search", query.search.is_some()),
    ] {
        if present {
            return Err(anyhow!(
                "a change view reads every session whose activity meets its commits' evidence \
                 windows; {flag} filters a listing and refuses it"
            ));
        }
    }
    // `None` is a pull request, read once the repository is open.
    let selection = match (change.selection()?, change.pr.is_some(), query.single(), window) {
        (Some(selection), _, None, None) => Some(selection),
        (None, true, None, None) => None,
        (_, true, Some(_), _) | (Some(_), _, Some(_), _) => {
            return Err(anyhow!(
                "--commit, --range, --branch, --commits-from and --pr select commits, and a \
                 session selection does not combine with them; `<SESSION> --by commit` divides \
                 one session across the repository's commits"
            ))
        }
        (_, true, None, Some(_)) | (Some(_), _, None, Some(_)) => {
            return Err(anyhow!(
                "--window does not combine with --commit, --range, --branch, --commits-from or \
                 --pr; `--window FROM..TO --by commit` divides a window's consumption across \
                 commits"
            ))
        }
        (None, false, Some(one), None) => Some(ChangeSelection::Session(one)),
        (None, false, None, Some(window)) => {
            let from = window.from.ok_or_else(|| {
                anyhow!("a change view of a window needs its start: --window FROM..[TO]")
            })?;
            Some(ChangeSelection::Window {
                from,
                to: window.to,
            })
        }
        (None, false, Some(_), Some(_)) => {
            return Err(anyhow!(
                "--window answers a selection of sessions; it does not combine with a session id"
            ))
        }
        (None, false, None, None) => {
            return Err(anyhow!(
                "a change view needs commits (--commit, --range, --branch, --commits-from or \
                 --pr), a session (`<SESSION> --by commit`) or a window (`--window FROM..TO --by commit`)"
            ))
        }
    };
    let directory = match &query.scope.project {
        Some(project) => project.clone(),
        None => std::env::current_dir()?,
    };
    let reader = agent_tapes_core::git_reader::GitReader::at(&directory)?.ok_or_else(|| {
        anyhow!("git is not installed; a change view reads its repository through git")
    })?;
    if reader.toplevel()?.is_none() {
        return Err(anyhow!(
            "{} is not inside a Git repository: run the change view inside one, or name one with \
             --project <PATH>",
            directory.display()
        ));
    }
    let repository =
        agent_tapes_core::change_attribution::Repository::with_reader(reader, &directory)?;
    let selection = match (selection, change.pr) {
        (Some(selection), _) => selection,
        (None, Some(number)) => {
            let pr = agent_tapes_core::pull_request::fetch(&directory, number)?;
            let selected = agent_tapes_core::pull_request::select(repository.reader(), &pr)?;
            ChangeSelection::PullRequest(Box::new(selected))
        }
        (None, None) => unreachable!("a change view without a selection was refused"),
    };
    let tiers = if change.tiers.is_empty() {
        agent_tapes_core::change_attribution::Tiers::all()
    } else {
        agent_tapes_core::change_attribution::Tiers::of(
            change.tiers.iter().copied().map(Into::into),
        )
    };
    let evidence = if evidence.is_empty() {
        None
    } else {
        Some(agent_tapes_core::attribution_evidence::read_paths(
            evidence,
        )?)
    };
    let usage = change_usage(
        &query.input.backends()?,
        &repository,
        Request {
            selection,
            by: dimensions,
            tiers,
            explain: change.explain,
            prices,
            evidence: evidence.as_deref(),
            evidence_only: change.evidence_only,
        },
    )?;
    if json {
        print_json(&change_usage_json(&usage, change.detail)?, &query.input)
    } else {
        print!("{}", render_change_usage(&usage, change.detail));
        Ok(())
    }
}
