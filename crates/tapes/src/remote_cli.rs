//! CLI argument assembly and transport wrappers for `--remote` commands.

use std::ffi::{OsStr, OsString};

use agent_tapes_core::model::{Transcript, TurnKind};
use anyhow::{anyhow, Result};

use crate::cli::{
    launch_label, LaunchArg, ReadArgs, ScopeArgs, SelectionArgs, SessionQueryArgs, SortArg,
    TailArg, TurnKindArgs, TurnsRangeArg,
};
use crate::remote;

/// The arguments a replica's own `tapes` is asked with. Flags are appended in
/// one place per direction so a transport command can be read without opening
/// the command that built it.
#[derive(Default)]
struct RemoteArgs(Vec<OsString>);

impl RemoteArgs {
    fn raw(&mut self, argument: impl AsRef<OsStr>) -> &mut Self {
        self.0.push(argument.as_ref().to_os_string());
        self
    }

    fn flag(&mut self, name: &str) -> &mut Self {
        self.raw(name)
    }

    fn flag_if(&mut self, name: &str, present: bool) -> &mut Self {
        if present {
            self.flag(name);
        }
        self
    }

    fn value(&mut self, name: &str, value: impl AsRef<OsStr>) -> &mut Self {
        let mut combined = OsString::from(name);
        combined.push("=");
        combined.push(value.as_ref());
        self.0.push(combined);
        self
    }

    fn positional(&mut self, value: &str) -> &mut Self {
        if value.starts_with('-') {
            self.raw("--");
        }
        self.raw(value)
    }

    fn value_if(&mut self, name: &str, value: Option<impl AsRef<OsStr>>) -> &mut Self {
        if let Some(value) = value {
            self.value(name, value);
        }
        self
    }

    fn scope(&mut self, scope: &ScopeArgs) -> &mut Self {
        self.flag_if("--here", scope.here);
        self.value_if("--project", scope.project.as_ref());
        self.flag_if("--global", scope.global)
    }

    fn into_vec(self) -> Vec<OsString> {
        self.0
    }
}

fn sort_label(sort: SortArg) -> &'static str {
    match sort {
        SortArg::Newest => "newest",
        SortArg::Oldest => "oldest",
    }
}

fn timestamp_arg(timestamp: agent_tapes_core::ActivityTimestamp) -> String {
    timestamp.to_rfc3339()
}

fn kind_labels(kinds: &[TurnKind]) -> String {
    kinds
        .iter()
        .map(|kind| kind.label())
        .collect::<Vec<_>>()
        .join(",")
}

/// A listing asked of a replica: the same selection this machine would apply
/// locally, resolved there, because the stores and the paths are the
/// replica's.
pub(crate) struct RemoteListQuery<'a> {
    pub(crate) harness: &'a Option<String>,
    pub(crate) scope: &'a ScopeArgs,
    pub(crate) limit: Option<usize>,
    pub(crate) model: &'a Option<String>,
    pub(crate) launch: Option<LaunchArg>,
    pub(crate) directory: &'a Option<String>,
    pub(crate) since: Option<agent_tapes_core::ActivityTimestamp>,
    pub(crate) until: Option<agent_tapes_core::ActivityTimestamp>,
    pub(crate) sort: SortArg,
    pub(crate) search: &'a Option<String>,
    pub(crate) search_turns: usize,
    pub(crate) full: bool,
    pub(crate) search_matches: usize,
    pub(crate) t3: bool,
}

pub(crate) fn remote_list_args(query: &RemoteListQuery<'_>) -> Vec<OsString> {
    let mut args = RemoteArgs::default();
    args.raw("list");
    args.scope(query.scope);
    args.value_if("--harness", query.harness.as_deref());
    args.value_if("--limit", query.limit.map(|limit| limit.to_string()));
    args.value_if("--model", query.model.as_deref());
    args.value_if("--launch", query.launch.map(launch_label));
    args.value_if("--directory", query.directory.as_deref());
    args.value_if("--since", query.since.map(timestamp_arg));
    args.value_if("--until", query.until.map(timestamp_arg));
    args.value("--sort", sort_label(query.sort));
    args.value_if("--search", query.search.as_deref());
    args.flag_if("--t3", query.t3);
    if query.full {
        args.raw("--full");
        args.value("--search-matches", query.search_matches.to_string());
    } else if query.search.is_some() {
        args.value(
            "--search-turns",
            if query.search_turns == usize::MAX {
                "all".to_owned()
            } else {
                query.search_turns.to_string()
            },
        );
    }
    args.into_vec()
}

/// A transcript read asked of a replica. The remote command is `show`, which
/// is the read `export` takes as well; the two differ only in the window and
/// in what the local side does with the answer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn remote_show_args(
    selection: &SelectionArgs,
    read: &ReadArgs,
    tail: Option<TailArg>,
    turn_range: Option<TurnsRangeArg>,
    exchange: bool,
    kinds: &TurnKindArgs,
    full: bool,
    turn_chars: Option<usize>,
) -> Vec<OsString> {
    let mut args = RemoteArgs::default();
    args.raw("show");
    args.value_if("--turn-chars", turn_chars.map(|limit| limit.to_string()));
    args.value_if("--title", selection.title.as_deref());
    args.flag_if("--latest", selection.latest);
    for exclude in &selection.exclude {
        args.value("--exclude", exclude);
    }
    args.value_if("--harness", selection.harness.as_deref());
    args.scope(&selection.scope);
    remote_read_args(&mut args, read, tail, turn_range, kinds, full);
    args.flag_if("--exchange", exchange);
    if let Some(session) = selection.session.as_deref() {
        args.positional(session);
    }
    args.into_vec()
}

/// The export asked of a replica. It is the replica's own `export` with the
/// caller's arguments, so the replica writes the bundles, on its own
/// filesystem, through the reader that holds the recording. A bundle
/// assembled from a transcript answer would not be the same artifact: tool
/// events are not part of the transcript wire contract, and a bundle that
/// silently held none would be worse than the refusal. `--bundle` therefore
/// names a directory on the replica.
pub(crate) fn remote_export_args(
    query: &SessionQueryArgs,
    read: &ReadArgs,
    kinds: &TurnKindArgs,
    full: bool,
    bundle: Option<&std::path::Path>,
) -> Vec<OsString> {
    let mut args = RemoteArgs::default();
    args.raw("export");
    args.value_if("--title", query.title.as_deref());
    args.flag_if("--latest", query.latest);
    for exclude in &query.exclude {
        args.value("--exclude", exclude);
    }
    args.value_if("--harness", query.harness.as_deref());
    args.value_if("--limit", query.limit.map(|limit| limit.to_string()));
    args.value_if("--model", query.model.as_deref());
    args.value_if("--launch", query.launch.map(launch_label));
    args.value_if("--directory", query.directory.as_deref());
    args.value_if("--since", query.since.map(timestamp_arg));
    args.value_if("--until", query.until.map(timestamp_arg));
    args.value_if("--sort", query.sort.map(sort_label));
    args.value_if("--search", query.search.as_deref());

    args.scope(&query.scope);
    args.value_if("--bundle", bundle);
    remote_read_args(&mut args, read, None, None, kinds, full);
    if let Some(session) = query.session.as_deref() {
        args.positional(session);
    }
    args.into_vec()
}

fn remote_read_args(
    args: &mut RemoteArgs,
    read: &ReadArgs,
    tail: Option<TailArg>,
    turn_range: Option<TurnsRangeArg>,
    kinds: &TurnKindArgs,
    full: bool,
) {
    args.value_if(
        "--read-bytes",
        read.read_bytes.map(|bytes| bytes.get().to_string()),
    );
    args.value_if("--tail", tail.map(TailArg::to_cli_value));
    args.value_if("--turns", turn_range.map(TurnsRangeArg::to_cli_value));
    args.value_if(
        "--origin",
        kinds.origin.map(|origin| origin.label().to_owned()),
    );
    if !kinds.only.is_empty() {
        args.value("--only", kind_labels(&kinds.only));
    }
    if !kinds.omit.is_empty() {
        args.value("--omit", kind_labels(&kinds.omit));
    }
    args.flag_if("--full", full);
}

fn remote_transport(
    destination: &str,
) -> std::result::Result<remote::Replica, remote::Unavailable> {
    let settings = remote::Settings::resolve().map_err(|error| {
        remote::Unavailable::new(
            destination,
            format!("the local transport cannot be configured: {error:#}"),
        )
    })?;
    remote::Replica::new(destination, settings)
}

pub(crate) fn remote_list(
    destination: &str,
    args: &[OsString],
) -> std::result::Result<agent_tapes_core::SessionList, remote::Unavailable> {
    let mut list: agent_tapes_core::SessionList =
        remote_transport(destination)?.json(args, agent_tapes_core::LIST_SCHEMA)?;
    for session in &mut list.sessions {
        session.source.replica = Some(destination.to_owned());
    }
    Ok(list)
}

pub(crate) fn remote_show(destination: &str, args: &[OsString]) -> Result<Transcript> {
    Ok(remote_transport(destination)?.json(args, agent_tapes_core::model::SESSION_SCHEMA)?)
}

/// The replica's export manifest, with every path named as the path it is:
/// one on the replica. `replica:/path` is the coordinate the caller can hand
/// to `scp` or `rsync`, and it is never read as a path on this machine.
pub(crate) fn remote_export(destination: &str, args: &[OsString]) -> Result<String> {
    let output = remote_transport(destination)?.output(args)?;
    let text = std::str::from_utf8(&output).map_err(|_| {
        anyhow!("remote replica {destination} unavailable: the export manifest is not UTF-8")
    })?;
    let mut rendered = format!("Replica: {destination}\n");
    for line in text.lines().filter(|line| !line.is_empty()) {
        let Some((path, size)) = line.split_once('\t') else {
            return Err(anyhow!(
                "remote replica {destination} unavailable: the export answered a line that is \
                 not a file manifest: {line}"
            ));
        };
        rendered.push_str(&format!("{destination}:{path}\t{size}\n"));
    }
    Ok(rendered)
}

/// A listing a replica could not answer. The empty session set is never read
/// as "the replica holds nothing": the cause and the destination are the
/// answer's substance, and the caller exits unsuccessfully with them.
pub(crate) fn unreachable_list(
    sort: SortArg,
    since: Option<agent_tapes_core::ActivityTimestamp>,
    until: Option<agent_tapes_core::ActivityTimestamp>,
    unavailable: &remote::Unavailable,
) -> agent_tapes_core::SessionList {
    agent_tapes_core::SessionList {
        schema: agent_tapes_core::LIST_SCHEMA,
        full_search: None,
        sort: sort.into(),
        activity: (since.is_some() || until.is_some())
            .then_some(agent_tapes_core::ActivityWindow { since, until }),
        sessions: Vec::new(),
        artifacts: Vec::new(),
        unavailable: vec![unavailable.diagnostic()],
        unreadable: Vec::new(),
        unsearched: Vec::new(),
        partial_search: Vec::new(),
        scanned: 0,
        scan_truncated: false,
        unplaced: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser;

    #[test]
    fn remote_args_formats_values_with_equals_and_orders_positional_last() {
        let mut args = RemoteArgs::default();
        args.raw("list").value("--search", "-foo");
        assert_eq!(
            args.into_vec(),
            vec![OsString::from("list"), OsString::from("--search=-foo")]
        );

        let cli = Cli::try_parse_from([
            "tapes",
            "show",
            "--tail",
            "5",
            "--turn-chars",
            "120",
            "--",
            "-hyphen-id",
        ])
        .unwrap();
        let Some(Command::Show {
            selection,
            read,
            tail,
            turns,
            exchange,
            kinds,
            full,
            turn_chars,
            ..
        }) = cli.command
        else {
            panic!("expected show command");
        };
        let forwarded = remote_show_args(
            &selection, &read, tail, turns, exchange, &kinds, full, turn_chars,
        );
        assert_eq!(
            forwarded,
            vec![
                OsString::from("show"),
                OsString::from("--turn-chars=120"),
                OsString::from("--tail=5"),
                OsString::from("--"),
                OsString::from("-hyphen-id"),
            ]
        );

        let cli = Cli::try_parse_from([
            "tapes",
            "export",
            "--bundle",
            "/tmp/out",
            "--",
            "-hyphen-id",
        ])
        .unwrap();
        let Some(Command::Export {
            query,
            read,
            kinds,
            full,
            bundle,
            ..
        }) = cli.command
        else {
            panic!("expected export command");
        };
        let forwarded = remote_export_args(&query, &read, &kinds, full, bundle.as_deref());
        assert_eq!(
            forwarded,
            vec![
                OsString::from("export"),
                OsString::from("--bundle=/tmp/out"),
                OsString::from("--"),
                OsString::from("-hyphen-id"),
            ]
        );
    }
}
