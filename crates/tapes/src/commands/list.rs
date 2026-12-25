//! Handlers for `capture`, `list`, `artifact`, and `endings`.

use agent_tapes_core::byte_size::ByteSize;
use agent_tapes_core::{Selection, Where};
use anyhow::{anyhow, Result};

use crate::cli::{
    id_selection, reject_installed_selection, InputArgs, LaunchArg, PriceArgs, ReadArgs, ScopeArgs,
    SortArg,
};
use crate::remote_cli::{remote_list, remote_list_args, unreachable_list, RemoteListQuery};
use crate::render::views::render_endings;
use crate::render::{
    print_availability_note, print_diagnostics, print_full_search, print_json, print_session_list,
    print_unplaced_note,
};
use crate::{liveness, self_token, t3_reference};

pub(crate) fn capture(
    session: String,
    harness: Option<String>,
    json: bool,
    input: InputArgs,
) -> Result<()> {
    input.validate_collection()?;
    let mut harness = harness;
    reject_installed_selection(&input, harness.as_deref(), &ScopeArgs::default())?;
    let backends = input.backends()?;
    let session = if session == self_token::TOKEN {
        let resolved = self_token::resolve(&input.backends()?)?;
        eprintln!("Note: {}.", resolved.report());
        resolved.id
    } else {
        session
    };
    let origin = if input.supplied() || input.native() {
        t3_reference::Origin::Supplied
    } else {
        t3_reference::Origin::Installed
    };
    let mut session = Some(session);
    t3_reference::rewrite(&mut session, &mut Vec::new(), &mut harness, origin)?;
    let session = session.expect("the rewrite keeps the session argument");
    let report = agent_tapes_core::capture_with_backends(
        &backends,
        id_selection(&session, harness.as_deref()),
    )?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "{} {} {} {}",
            report.harness, report.session, report.store_path_class, report.state
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn list(
    harness: Option<String>,
    scope: ScopeArgs,
    limit: Option<usize>,
    model: Option<String>,
    launch: Option<LaunchArg>,
    directory: Option<String>,
    since: Option<agent_tapes_core::ActivityTimestamp>,
    until: Option<agent_tapes_core::ActivityTimestamp>,
    sort: SortArg,
    search: Option<String>,
    search_turns: usize,
    full: bool,
    search_matches: usize,
    input: InputArgs,
    json: bool,
    prices: PriceArgs,
    remote: Option<String>,
    t3: bool,
) -> Result<()> {
    input.validate_bulk()?;
    if t3 && (input.supplied() || input.native()) {
        return Err(anyhow!(
            "--t3 selects threads of the installed T3 store and nothing from a supplied input or --native-store"
        ));
    }
    reject_installed_selection(&input, harness.as_deref(), &scope)?;
    if since
        .zip(until)
        .is_some_and(|(since, until)| since >= until)
    {
        return Err(anyhow!("--since must be earlier than --until"));
    }
    if remote.is_some() && input.native() {
        return Err(anyhow!("--native-store conflicts with --remote"));
    }
    if remote.is_some() && prices.prices.is_some() {
        return Err(anyhow!(
            "--prices prices a local read; a replica's answer under --remote is not priced"
        ));
    }
    if let Some(destination) = remote.as_deref() {
        let args = remote_list_args(&RemoteListQuery {
            harness: &harness,
            scope: &scope,
            limit,
            model: &model,
            launch,
            directory: &directory,
            since,
            until,
            sort,
            search: &search,
            search_turns,
            full,
            search_matches,
            t3,
        });
        let result = remote_list(destination, &args);
        let (result, failure) = match result {
            Ok(result) => (result, None),
            Err(unavailable) => (
                unreachable_list(sort, since, until, &unavailable),
                Some(unavailable),
            ),
        };
        if json {
            print_json(&result, &input)?;
        } else {
            println!("Replica: {destination}");
            print_session_list(&result.sessions);
            print_availability_note(&result);
            print_full_search(&result);
        }
        if let Some(unavailable) = failure {
            return Err(unavailable.into());
        }
        return Ok(());
    }
    if full {
        eprintln!(
            "Searching whole recordings; --limit bounds sessions read after metadata filters."
        );
    } else if search.is_some() {
        eprintln!(
            "Searching a bounded window of normalized turns in each candidate session before applying --limit."
        );
    }
    let t3_index = if input.supplied() || input.native() {
        t3_reference::ListingIndex::default()
    } else {
        t3_reference::ListingIndex::load(t3)?
    };
    let t3_ids = t3.then(|| t3_index.native_ids());
    let filters = agent_tapes_core::ListFilters {
        model: model.as_deref(),
        launch: launch.map(Into::into),
        directory: directory.as_deref(),
        since,
        until,
        search: search.as_deref(),
        search_turns: Some(search_turns),
        native_ids: t3_ids.as_ref(),
    };
    let result = if full {
        let selected_scope = if input.supplied() {
            None
        } else {
            scope.within().resolve()?
        };
        agent_tapes_core::search::list(
            &input.backends()?,
            harness.as_deref(),
            selected_scope.as_ref(),
            &filters,
            agent_tapes_core::search::Options {
                limit: limit.unwrap_or(20),
                sort: sort.into(),
                match_limit: search_matches,
            },
        )?
    } else if input.supplied() {
        let backends = input.backends()?;
        agent_tapes_core::list_with_backends_options(
            &backends,
            None,
            None,
            limit.unwrap_or(20),
            &filters,
            sort.into(),
        )?
    } else {
        let mut result = agent_tapes_core::list_with_backends_options(
            &input.backends()?,
            harness.as_deref(),
            scope.within().resolve()?.as_ref(),
            limit.unwrap_or(20),
            &filters,
            sort.into(),
        )?;
        liveness::annotate(&mut result.sessions);
        result
    };
    let mut result = result;
    t3_index.annotate(&mut result, t3);
    if let Some(table) = prices.table()? {
        for session in &mut result.sessions {
            session.price(&table);
        }
    }
    if json {
        print_json(&result, &input)?;
    } else {
        print_session_list(&result.sessions);
        print_availability_note(&result);
        print_full_search(&result);
    }
    Ok(())
}

pub(crate) fn artifact(
    session: String,
    reference: String,
    bytes: ByteSize,
    json: bool,
    input: InputArgs,
) -> Result<()> {
    if input.supplied() {
        return Err(anyhow!("artifact requires a native recording"));
    }
    let transcript = agent_tapes_core::show_with_backends(
        &input.backends()?,
        Selection::IdInHarness {
            id: &session,
            harness: "claude",
        },
        1,
    )?;
    let artifact = agent_tapes_core::artifact::read(
        &transcript.session,
        &reference,
        usize::try_from(bytes.get())?,
    )?;
    if json {
        println!("{}", serde_json::to_string(&artifact)?);
    } else {
        println!(
            "bytes: {}; truncated: {}; sha256: {}; encoding: {}",
            artifact.bytes, artifact.truncated, artifact.sha256, artifact.encoding
        );
        print!("{}", artifact.body);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn endings(
    harness: Option<String>,
    scope: ScopeArgs,
    limit: Option<usize>,
    model: Option<String>,
    launch: Option<LaunchArg>,
    directory: Option<String>,
    since: Option<agent_tapes_core::ActivityTimestamp>,
    until: Option<agent_tapes_core::ActivityTimestamp>,
    sort: SortArg,
    search: Option<String>,
    input: InputArgs,
    read: ReadArgs,
    tail: usize,
    text: bool,
    json: bool,
) -> Result<()> {
    input.validate_bulk()?;
    read.refuse_supplied(&input)?;
    reject_installed_selection(&input, harness.as_deref(), &scope)?;
    if since
        .zip(until)
        .is_some_and(|(since, until)| since >= until)
    {
        return Err(anyhow!("--since must be earlier than --until"));
    }
    if search.is_some() {
        eprintln!(
            "Searching a bounded window of normalized turns in each candidate session before applying --limit."
        );
    }
    let selection = agent_tapes_core::SessionSelection {
        within: if input.supplied() {
            Where::Global
        } else {
            scope.within()
        },
        harness: if input.supplied() {
            None
        } else {
            harness.as_deref()
        },
        limit,
        filters: agent_tapes_core::ListFilters {
            model: model.as_deref(),
            launch: launch.map(Into::into),
            directory: directory.as_deref(),
            since,
            until,
            search: search.as_deref(),
            search_turns: None,
            native_ids: None,
        },
        sort: sort.into(),
    };
    let report = if input.supplied() {
        let backends = input.backends()?;
        agent_tapes_core::endings::endings_with_backends(&backends, &selection, tail, text)?
    } else {
        let mut report = agent_tapes_core::endings::endings_with_backends(
            &read.backends(&input)?,
            &selection,
            tail,
            text,
        )?;
        liveness::annotate_endings(&mut report.endings);
        report
    };
    if json {
        print_json(&report, &input)?;
    } else {
        print!("{}", render_endings(&report));
        for session in &report.unread {
            println!(
                "Unread: {} session {}: {}",
                session.harness, session.id, session.error
            );
        }
        print_diagnostics(
            report.scan_truncated,
            report.scanned,
            &report.unreadable,
            &report.unsearched,
            &report.partial_search,
            &report.unavailable,
        );
        print_unplaced_note(report.unplaced.as_ref(), report.scanned);
    }
    Ok(())
}
