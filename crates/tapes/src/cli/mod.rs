//! Top-level CLI parser and subcommand definitions.

pub(crate) mod args;

pub(crate) use args::*;

use std::path::PathBuf;

use agent_tapes_core::brief::DEFAULT_BRIEF_TAIL;
use agent_tapes_core::byte_size::{ByteBound, ByteSize};
use agent_tapes_core::endings::DEFAULT_ENDINGS_TAIL;
use agent_tapes_core::span::{Instant, SpanBounds};
use agent_tapes_core::window::{QuotaAt, WindowBounds};
use clap::{Parser, Subcommand};

use crate::{guide, prices};

#[derive(Parser)]
#[command(
    name = "tapes",
    version,
    about = "Read and export coding-agent sessions",
    after_help = "Run `tapes` with no arguments for the map of what it does, and `tapes guide` for the topics behind it.\nPass `tapes <command> --help` for full command contracts, or `tapes guide --search TEXT` to search guide and help.\n\nExit 2 is misuse; exit 75 is a transient failure (such as a busy store)."
)]
pub(crate) struct Cli {
    /// Absent prints the map: what tapes owns, the order the commands are
    /// used in, and how to judge what comes back.
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl Command {
    /// The selector this command reads its session from, where it has one.
    pub(crate) fn selector_mut(&mut self) -> Option<&mut dyn SelfSelectable> {
        match self {
            Command::Show { selection, .. }
            | Command::Page { selection, .. }
            | Command::HistorySearch { selection, .. }
            | Command::Metadata { selection, .. }
            | Command::Child { selection, .. }
            | Command::Lineage { selection, .. }
            | Command::Brief { selection, .. }
            | Command::Workset { selection, .. } => Some(selection),
            Command::Events {
                selection: query, ..
            }
            | Command::Timeline { query, .. }
            | Command::Stats { query, .. }
            | Command::Usage { query, .. }
            | Command::Export { query, .. } => Some(query),
            _ => None,
        }
    }

    /// The replica this command reads from, where it names one.
    pub(crate) fn remote_destination(&self) -> Option<&str> {
        match self {
            Command::List { remote, .. }
            | Command::Show { remote, .. }
            | Command::Export { remote, .. } => remote.as_deref(),
            _ => None,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Read a persisted tool output using its opaque show/events reference.
    ///
    /// Only native Claude recordings support confined no-follow reads.
    /// JSON uses tapes-artifact/1 with bytes, truncated, sha256, encoding and body.
    Artifact {
        session: String,
        #[arg(long)]
        reference: String,
        /// Returned byte budget: default 64 KiB, maximum 4 MiB.
        #[arg(long, default_value = "64KiB")]
        bytes: ByteSize,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        input: InputArgs,
    },
    /// Report one recording's custody as tapes-capture/2.
    ///
    /// Installed harness stores are unpinned; explicit native sources report
    /// caller-selected-native-store. Selection and export do not assert immutable
    /// native bytes.
    Capture {
        #[command(flatten)]
        input: InputArgs,
        /// Exact session id, an unambiguous prefix, `self`, or a T3 Code thread
        /// link or thread id.
        /// Identity mismatches refuse prefix fallback; a correct exact match wins
        /// even after another candidate's read failure. The filename/header rule
        /// also applies to Pi's explicit recording file. Recording reads accept only
        /// regular opened files and never wait for FIFO writers. Identity-bearing
        /// records must match the selected native session in the opening and bounded
        /// tail, or throughout a full read. Repeated directory recording IDs choose the newest
        /// modification time, then the lexically first locator, as listing does.
        /// --native-file selects one locator explicitly. Listing prefilters with uncertain native
        /// identity defer to normalization and its diagnostics.
        session: String,
        /// Restrict ID or prefix lookup to one harness.
        #[arg(long)]
        harness: Option<String>,
        /// Render the versioned report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List available sessions.
    ///
    /// Human output keeps the exact session id in
    /// the ID column and puts any present-tense state in a separate LIVE
    /// column. If agent-status is unavailable, malformed, oversized, or
    /// slower than its 250 ms deadline, LIVE is blank. Native recording probes
    /// accept only regular opened files and never wait for FIFO writers.
    /// Identity-bearing records must match the discovered native session in
    /// a recording's opening and in its retained tail; a recording whose tail
    /// names another session is reported unavailable, never listed under the
    /// opening's identity. Uncertain prefilters defer to normalization and its
    /// diagnostics. Installed sessions a T3 Code thread runs on carry a `t3`
    /// object in JSON, and the T3 title in TITLE when no title is recorded.
    List {
        /// Restrict results to one harness.
        #[arg(long)]
        harness: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Take at most this many sessions from each harness [default: 20].
        /// Scope and filters apply first. With --search --full, this bounds
        /// sessions read globally before content matching; withheld candidates
        /// are reported by full_search.selection_truncated.
        #[arg(long)]
        limit: Option<usize>,
        /// Match case-insensitively against the full model identity shown in
        /// the MODEL column: the id and, when present, its `id (variant)`
        /// spelling. Sessions without a model never match.
        #[arg(long, value_name = "SUBSTRING")]
        model: Option<String>,
        /// Keep sessions the harness records as interactive or headless.
        /// Pi records one only with `tapes install pi`, OpenCode with `tapes install opencode`, and
        /// sessions without a recognized marker never match.
        #[arg(long, value_enum, value_name = "MODE")]
        launch: Option<LaunchArg>,
        /// Match case-insensitively against the recorded directory path.
        /// Sessions without a directory never match.
        #[arg(long, value_name = "SUBSTRING")]
        directory: Option<String>,
        /// Keep sessions whose newest recorded activity, `last_activity_at`,
        /// is at or after this timestamp. RFC 3339 timestamps with an offset
        /// and bare YYYY-MM-DD dates are accepted.
        #[arg(long, value_name = "TIMESTAMP", value_parser = agent_tapes_core::parse_activity_timestamp)]
        since: Option<agent_tapes_core::ActivityTimestamp>,
        /// Keep sessions whose newest recorded activity, `last_activity_at`,
        /// is before this timestamp. RFC 3339 timestamps with an offset and
        /// bare YYYY-MM-DD dates are accepted.
        #[arg(long, value_name = "TIMESTAMP", value_parser = agent_tapes_core::parse_activity_timestamp)]
        until: Option<agent_tapes_core::ActivityTimestamp>,
        /// Order by `last_activity_at`: newest first by default, or oldest
        /// first. The order decides which sessions --limit keeps: each
        /// harness's newest matches, or its oldest, which inspects every
        /// candidate the scan reaches. Equal timestamps are ordered by
        /// session id, then harness.
        #[arg(long, value_enum, default_value_t = SortArg::Newest)]
        sort: SortArg,
        /// Match case-insensitively against normalized turns. Bounded searches
        /// precede --limit; --search-turns selects their turn window. Partial
        /// bounded nonmatches report partial coverage. --full searches whole
        /// recordings after --limit. Read failures are unsearched, and a
        /// preflight notice goes to stderr.
        #[arg(long, value_name = "SUBSTRING")]
        search: Option<String>,
        /// Number of normalized turns to search in each bounded read. `all`
        /// searches every retained turn; source byte and record bounds apply.
        #[arg(long, value_name = "N|all", default_value = "32", requires = "search", value_parser = parse_search_turns)]
        search_turns: usize,
        /// Stream whole recordings after metadata and scope filters. --limit
        /// bounds sessions read globally. full_search reports selection
        /// truncation and coverage for matches and nonmatches; coordinates
        /// carry zero-based ordinal, kind, timestamp and record reference.
        /// whole_recording_read requires no gaps, skipped records or bounds.
        #[arg(long, requires = "search", conflicts_with = "search_turns")]
        full: bool,
        /// Maximum matching turn coordinates retained per session in a whole
        /// search. Overflow sets matches_truncated without stopping the read.
        #[arg(long, default_value = "100", requires = "full")]
        search_matches: usize,

        #[command(flatten)]
        input: InputArgs,
        /// Render results as JSON. Matching sessions may include optional
        /// `launch`, `live`, and `accounting` fields; accounting states the
        /// basis and coverage of any recorded cost or token counters.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        prices: PriceArgs,
        /// Answer from a named replica over ssh: run its own tapes with the
        /// same arguments and read its JSON. Every session then names that
        /// replica, its live state is whatever the replica reported, and
        /// scope paths resolve on the replica. A replica that cannot answer
        /// is reported unavailable with the cause and the destination, never
        /// as an empty listing.
        #[arg(long, value_name = "SSH-DESTINATION", conflicts_with = "input")]
        remote: Option<String>,
        /// Only sessions a T3 Code thread of the installed store maps to,
        /// before --limit and with every other filter. Fails without a
        /// readable T3 store. Forwarded under --remote, where the replica
        /// answers from its own store.
        #[arg(long)]
        t3: bool,
    },
    /// Show one session's turns (default: newest 100 within the read bound).
    ///
    /// Pass `--turns FIRST..LAST` for an inclusive 0-based turn slice (using
    /// whole-recording ordinals on installed stores), `--tail N|all` to set or
    /// lift the turn display window, or `--full` to read every turn (streaming
    /// whole installed recordings, or lifting the 100-turn display window on
    /// supplied inputs within `--scan-bytes`/`--decoded-bytes`/`--record-bytes`/`--output-bytes`).
    ///
    /// The session carries a source descriptor and optional
    /// activity timestamps. Claude compaction boundaries are notices with typed
    /// context-event measurements and preserved anchors; use --full or history
    /// pages to retrieve retained pre-compaction messages. Claude file attachments
    /// are ambient file references with bounded text bodies and recorded line
    /// ranges; compact references have no body. Referenced files are never opened.
    /// Instructions are ambient file references; environment snapshots and changes
    /// are ambient notices with bounded text. Prompt snapshots retain only prompt
    /// character and tool counts and the recorded systemTurns boolean, without bodies.
    /// Attachment bodies retain at most 64Ki characters per field; cuts carry
    /// read-bound availability and omitted_reason. Repeated records stay separate.
    /// Other attachment types remain unrecognized. Claude api-request-blob records,
    /// which restate a sent request's system prompt and messages, become no turn.
    /// Complete persisted-output tool results show their preview and a reference-only
    /// file with its recorded size label and opaque artifact reference; this view
    /// never reads the external body. Use artifact for an explicit confined read.
    /// Every turn carries a
    /// `kind` naming what the harness
    /// recorded it as, and a user turn holding a harness command, notice, or
    /// attached context is headed `user/<kind>` rather than `user`. The human
    /// header names a recognized launch mode and marks a matching live session
    /// when agent-status is reachable,
    /// and a verified trailing record is named when the store ends after its
    /// last rendered turn. Activity comparisons use the whole-second
    /// timestamps shown to the reader. Claude subagent count notes report
    /// failed directory enumeration instead of a count. JSON adds `locations`:
    /// the distinct places the recording shows the session working, as
    /// changes only, in recording order, each `at` (record time), `cwd`, and
    /// the `branch`, `head_commit` and `repository_url` the harness recorded
    /// (a field it did not record is absent). `coverage` is `whole` for a
    /// --full read and `from-window-start` for a bounded tail read, whose first
    /// place is where the window opens. At most the newest 1024 are kept and
    /// `omitted` counts the older ones dropped. Claude records a directory and
    /// branch on every message; Codex a directory, branch, commit and
    /// repository on its header and a directory on each turn; Pi and OpenCode
    /// only the session's directory.
    Show {
        /// Cap each shown turn's text at N Unicode characters. JSON includes
        /// text_truncated: true and the original text_chars on capped turns;
        /// human output names the omitted character count. Native content
        /// parts and other metadata retain their own bounds. Applies to
        /// bounded, --full, supplied-input, and remote reads.
        #[arg(long, value_name = "N")]
        turn_chars: Option<usize>,
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Show only the final N turns, or `all` for every read turn
        /// [default: 100 unless --full or --turns is given]. Under --exchange,
        /// --only, or --omit it counts kept turns.
        #[arg(long, value_name = "N|all", value_parser = parse_tail_arg)]
        tail: Option<TailArg>,
        /// Show only turns whose 0-based ordinal lies in the inclusive range
        /// FIRST..LAST (also accepts N, FIRST.., or ..LAST). Installed stores
        /// stream from ordinal 0 so turn numbers match `--full` and
        /// `timeline --full`; supplied inputs slice the read turns before
        /// kind filtering and `--output-bytes` checks.
        #[arg(long, value_name = "FIRST..LAST", value_parser = parse_turns_range, conflicts_with = "read_bytes")]
        turns: Option<TurnsRangeArg>,
        /// Keep only the exchange: operator requests and the agent's visible
        /// text. Shorthand for --only operator,assistant.
        #[arg(long, conflicts_with_all = ["only", "omit"])]
        exchange: bool,
        #[command(flatten)]
        kinds: TurnKindArgs,
        /// Read every turn instead of the bounded tail or 100-turn window. On
        /// installed recordings (Antigravity, Claude, Codex, Pi, OpenCode),
        /// streams the whole recording turn by turn so memory follows one record
        /// rather than the file, with a SHA-256 source_prefix_digest pin when
        /// established; OpenCode pages every message oldest first and its stable
        /// database keeps cutting part text at 4000 characters (2000 for tool
        /// payloads), reported as a source bound, and unreadable database rows
        /// are `malformed-record` gaps. On supplied inputs (`--input`), lifts
        /// the 100-turn display window while remaining bounded by `--scan-bytes`,
        /// `--decoded-bytes`, `--record-bytes`, and `--output-bytes`. Every turn
        /// is shown unless --tail or --turns narrows it.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Render the session as JSON. The session may include optional
        /// `live`, `accounting`, and `trailing_record` fields supplied by its
        /// authorities. Antigravity, Claude, Pi and Codex include
        /// `model_observation` and ordered `model_selections` with first/last
        /// timestamp and native id. `head_read: false` marks partial selection
        /// coverage. Antigravity, Claude and Pi assistant turns carry their
        /// record's model and effort (`variant`).
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        prices: PriceArgs,
        /// Read the session from a named replica over ssh: run its own tapes
        /// with the same arguments and read its JSON. The session then names
        /// that replica, its live state is whatever the replica reported, and
        /// scope paths resolve on the replica. A replica that cannot answer
        /// refuses with the cause and the destination, never as a completed
        /// session.
        #[arg(long, value_name = "SSH-DESTINATION", conflicts_with = "input")]
        remote: Option<String>,
    },
    /// Read a T3 Code thread's host-projected operator prompts and closing
    /// assistant replies (`tapes-exchange/1`).
    ///
    /// Reads T3 Code's local `statev2.sqlite` strictly read-only through
    /// thread-indexed queries and emits a separate host view (`basis:
    /// "t3-projection"`). T3 projection text is a mutable host read model, not
    /// an authoritative provider recording; this command never mutates native
    /// `Turn.origin`. For authoritative provider bytes, read the native
    /// recording with `tapes show <native> --turns`.
    ///
    /// Probes required tables and columns before querying and refuses clearly
    /// by name when any are missing; absent optional JSON fields are omitted.
    ///
    /// Narrow operator classification: a user-role message is classified as
    /// `operator` ONLY when `createdBy == "user"`, `creationSource` is `"web"`
    /// or `"mobile"`, and none of `senderThreadId`, `scheduledTaskId`,
    /// `delegatedCompletion`, or `notification` are present. `user/server` rows
    /// are kept raw and counted (never promoted to `operator`). Missing
    /// `createdBy` is counted as `unrecorded` (never defaulted to `user`).
    ///
    /// Default window: the last 3 classified operator prompts ordered by
    /// `(created_at, message_id)`, each paired with the closing assistant
    /// message before the next user-role row (`input_intent` joined from
    /// `turn_items.messageId` is metadata only; no steer-walking heuristic),
    /// plus an 8-row compact operator-prompt index (`message_id`, `created_at`,
    /// raw `input_intent`, 80-char snippet).
    ///
    /// Between operator prompts, `intervening_by_origin` counts other inputs.
    /// `later_assistant` shows the last assistant activity after such an input.
    /// It may concern another task and establishes neither attribution nor completion.
    ///
    /// When available, `provider_handoff` shows the latest prepared provider
    /// switch into the active session and exact prompt-index coverage.
    /// See `tapes guide t3` for limits and recovery.
    ///
    /// Pass `--delegates` to include host-projected delegates from
    /// `orchestration_v2_projection_subagents` across all provider spans of
    /// the thread (`delegates_summary` + `delegates`, still `basis:
    /// "t3-projection"`). Active delegates (`running`, then `queued`/`pending`)
    /// are ordered ahead of terminal statuses, newest-first within each group,
    /// and retained first under `--max-bytes`. Pass `--delegate-status STATUS`
    /// (which implies `--delegates`) to return only delegates with that status
    /// while keeping thread-wide counts in `delegates_summary`.
    /// `provider_native` rows carry `native_lineage: true`; `app_owned` rows
    /// carry `native_lineage: false`. This host section never alters
    /// `tapes lineage` (`tapes-lineage/5`), which remains strictly
    /// native-evidence-only.
    Exchange {
        /// T3 Code thread link (`http(s)://<origin>/<env>/<thread>`,
        /// `t3-thread://v2/<env>/<thread>`, `t3-thread://v1/<thread>`, also
        /// inside `<...>`) or bare thread id.
        #[arg(value_name = "T3-LINK|THREAD-ID")]
        thread: String,
        /// Number of classified operator prompts to return in the exchange
        /// window [default: 3, max: 200].
        #[arg(long, default_value_t = agent_tapes_core::t3_exchange::DEFAULT_EXCHANGE_PROMPTS, value_name = "N")]
        prompts: usize,
        /// Inclusive lower bound on classified operator prompts: a `message_id`
        /// in this thread or an RFC 3339 timestamp. When set, takes the first
        /// `--prompts` prompts from this bound forward.
        #[arg(long, value_name = "MESSAGE-ID|TS")]
        from: Option<String>,
        /// Inclusive upper bound on classified operator prompts: a `message_id`
        /// in this thread or an RFC 3339 timestamp.
        #[arg(long, value_name = "MESSAGE-ID|TS")]
        to: Option<String>,
        /// Cap each prompt and assistant message's text at N Unicode
        /// characters [default: 4000], marking capped messages with
        /// `text_truncated: true` and original `text_chars`.
        #[arg(long, default_value_t = agent_tapes_core::t3_exchange::DEFAULT_TURN_CHARS, value_name = "N")]
        turn_chars: usize,
        /// Maximum response byte budget [default: 64KiB, range: 1KiB..8MiB].
        /// Excess text is capped and older pairs or lower-priority delegates
        /// dropped with explicit truncation markers (active delegates are
        /// retained first).
        #[arg(long, default_value_t = ByteSize::new(agent_tapes_core::t3_exchange::DEFAULT_MAX_BYTES as u64), value_name = "BYTES")]
        max_bytes: ByteSize,
        /// Include T3 host-projected delegates (`orchestration_v2_projection_subagents`)
        /// across all provider spans of the thread (`basis: "t3-projection"`),
        /// ordered active-first (`running`, then `queued`/`pending`, then
        /// terminal statuses), newest-first within each group. Refuses cleanly
        /// by name if the subagents table or required columns are absent.
        /// Never affects `tapes lineage`.
        #[arg(long)]
        delegates: bool,
        /// Filter host-projected delegates to one status (for example
        /// `running`, `completed`, `failed`, or `idle`). Implies `--delegates`;
        /// `delegates_summary` still carries thread-wide counts across all
        /// statuses.
        #[arg(long, value_name = "STATUS")]
        delegate_status: Option<String>,
        /// Maximum number of delegate rows to return in the CLI view
        /// [default: 32]. Active delegates are ordered first; `delegates_summary`
        /// still carries thread-wide counts.
        #[arg(long, default_value_t = 32, value_name = "N")]
        max_delegates: usize,
        /// Render the host view as `tapes-exchange/1` JSON.
        #[arg(long)]
        json: bool,
    },
    /// Page typed items from one native recording with cursor positions.
    ///
    /// Emits tapes-recording-page/1. Default: tail. Positions are gaps: --after starts at that gap, --before
    /// ends there. --head starts at the beginning; --from-offset uses a committed
    /// file byte offset. --bound stops a file read exactly at its gap with stop
    /// bound. Keep end to follow appends; keep start to load older items.
    /// Claude is record-local; Codex retains runtime mirrors; Pi includes all
    /// branches; Antigravity corroborates conversations/<id>.db (T3 ACP or
    /// standalone CLI, including --native-store antigravity --native-root) and
    /// pages brain/<id>/.system_generated/logs/transcript_full.jsonl. Item
    /// identity is start; native_id is a record/entry ID shared by its parts.
    /// message_id groups native messages (or Antigravity step_index records).
    /// parent_id links Claude/Pi entries or OpenCode parent messages;
    /// Antigravity and Codex omit it. Complete native content is always
    /// present. Tool status uses running/completed/failed/
    /// never-finished/unknown only from a call's own execution-state record
    /// (OpenCode or Codex runtime). Antigravity, Claude/Pi and Codex response
    /// calls omit it; results carry outcomes (Antigravity generic results map
    /// DONE/ERROR/RUNNING without a call_id). Abandoned OpenCode tools
    /// have one never-finished call and no result. Title/metadata/caller and search arguments are
    /// normalized fields. OpenCode requires the stable database and rejects
    /// changed parts. Supplied exports and remote reads have no positions.
    Read {
        /// Native session ID or unambiguous prefix. Resolve once, then retain
        /// the returned positions. Discovery uses bounded identity openings.
        session: String,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, requires = "native_root")]
        native_store: Option<String>,
        #[arg(long, requires = "native_store")]
        native_root: Option<PathBuf>,
        #[arg(long, requires = "native_store")]
        native_file: Option<PathBuf>,
        /// Read a Claude child separately, qualified by this parent session.
        #[arg(long)]
        reference: Option<String>,
        /// Read forwards from the beginning.
        #[arg(long)]
        head: bool,
        /// Stop at this opaque gap; file recordings only. The page reports bound.
        #[arg(long)]
        bound: Option<String>,
        /// Read forwards from a native file byte offset (zero or after a newline).
        #[arg(long)]
        from_offset: Option<u64>,
        #[arg(long)]
        before: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 40)]
        items: usize,
        /// Native content once plus serialized item metadata, counted without
        /// allocating serialized items. Text/tool projections share that payload
        /// budget; duplicate wire projections and the envelope are additional.
        /// Oversized refusals carry needed/start/end in tapes-recording-error/1.
        #[arg(long, default_value_t = ByteSize::new(1024 * 1024))]
        bytes: ByteSize,
        /// Source scan budget (1B..64MiB); independent of output bytes.
        /// A scan stop can underfill filtered pages: resume from start/end.
        /// Files also read a <=1MiB identity header, reread the source window
        /// for verification, and hash at most the preceding record's last 4KiB
        /// plus its newline. OpenCode parts are bounded by min(read-bytes,4MiB),
        /// under its 8MiB transport. Only unfinished parts in the newest message
        /// without completion/error are pending; older ones are never-finished.
        /// stop says why this page ended. Followers check pending/pending_bytes
        /// for unfinished input even when an item/byte/scan limit ended the page.
        /// pending_bytes describes file suffixes; pending names database parts.
        /// SQLite session scan/sort work is not bounded by response bytes.
        /// Refusals include changed/replaced, unavailable and scan-budget
        /// (needed when known); busy stores retain exit 75. JSON retryable equals
        /// the library is_transient result; retry only when true, not on the
        /// unavailable kind alone. JSON direction
        /// conflicts use tapes-recording-error/1. Unknown stops permit consuming
        /// items and saving bounds: continue on progress, otherwise wait.
        #[arg(long, default_value_t = ByteSize::new(8 * 1024 * 1024))]
        read_bytes: ByteSize,
        /// Wanted item kinds, comma-separated; empty selects every kind.
        /// user,assistant,reasoning,tool-call,tool-result,control,ambient,notice,unknown.
        #[arg(long, value_delimiter = ',')]
        kind: Vec<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        input: Vec<PathBuf>,
        #[arg(long, hide = true)]
        input_format: Option<String>,
        #[arg(long, hide = true)]
        remote: Option<String>,
    },
    /// Read one bounded page of older Claude or Codex history.
    ///
    /// Emits tapes-page/12, including absolute record references and read evidence. A page decodes
    /// only the records inside its byte range, so a turn's kind matches the one
    /// a whole read gives it. Resume with the returned cursor.
    Page {
        #[command(flatten)]
        selection: SelectionArgs,
        #[arg(long)]
        cursor: Option<String>,
        /// Hash a fixed prefix up to 1GiB in one streaming pass with bounded memory.
        /// Later pages verify their chunks, ignore appends beyond the pinned end,
        /// and refuse replacement, truncation or an edit in a chunk they reach.
        /// Continue with --cursor alone; a strict walk must restart to acquire a pin.
        /// Use --bytes equal to the reported chunk size to limit verification reads
        /// (at most 3 × 4MiB per page). Chunks already passed are not rechecked;
        /// changes during hashing are part of its observation. A pin preserves no
        /// bytes through a rewrite: read a captured copy with --native-store instead.
        #[arg(long, conflicts_with = "cursor")]
        pin: bool,
        /// Maximum payload bytes per page, between 1KiB and 4MiB.
        /// The one alignment byte read before the page is counted separately.
        #[arg(long, default_value_t = ByteSize::new(agent_tapes_core::history::DEFAULT_BYTES as u64))]
        bytes: ByteSize,
        #[arg(long)]
        json: bool,
    },
    /// Search normalized historical turns within an explicit page budget.
    ///
    /// Retains coverage gaps. JSON uses tapes-history-search/11; matches retain source references, native IDs,
    /// kinds and timestamps. Page bounds and ordinals are page-local coordinates.
    HistorySearch {
        #[command(flatten)]
        selection: SelectionArgs,
        #[arg(long)]
        cursor: Option<String>,
        /// Hash a fixed prefix up to 1GiB in one streaming pass with bounded memory.
        /// Later pages verify their chunks, ignore appends beyond the pinned end,
        /// and refuse replacement, truncation or an edit in a chunk they reach.
        /// Continue with --cursor alone; a strict walk must restart to acquire a pin.
        /// Use --bytes equal to the reported chunk size to limit verification reads
        /// (at most 3 × 4MiB per page). Chunks already passed are not rechecked;
        /// changes during hashing are part of its observation. A pin preserves no
        /// bytes through a rewrite: read a captured copy with --native-store instead.
        #[arg(long, conflicts_with = "cursor")]
        pin: bool,
        #[arg(long, default_value_t = ByteSize::new(agent_tapes_core::history::DEFAULT_BYTES as u64))]
        bytes: ByteSize,
        /// Maximum pages to read, between 1 and 32.
        #[arg(long, default_value_t = 1)]
        pages: usize,
        #[arg(long)]
        search: String,
        #[arg(long)]
        json: bool,
    },
    /// Recover recorded model observations outside the usual source tail.
    ///
    /// Emits a models-only tapes-page/12 projection, with explicit history coverage.
    /// JSON uses tapes-metadata-history/11.
    Metadata {
        #[command(flatten)]
        selection: SelectionArgs,
        #[arg(long)]
        cursor: Option<String>,
        /// Hash a fixed prefix up to 1GiB in one streaming pass with bounded memory.
        /// Later pages verify their chunks, ignore appends beyond the pinned end,
        /// and refuse replacement, truncation or an edit in a chunk they reach.
        /// Continue with --cursor alone; a strict walk must restart to acquire a pin.
        /// Use --bytes equal to the reported chunk size to limit verification reads
        /// (at most 3 × 4MiB per page). Chunks already passed are not rechecked;
        /// changes during hashing are part of its observation. A pin preserves no
        /// bytes through a rewrite: read a captured copy with --native-store instead.
        #[arg(long, conflicts_with = "cursor")]
        pin: bool,
        #[arg(long, default_value_t = ByteSize::new(agent_tapes_core::history::DEFAULT_BYTES as u64))]
        bytes: ByteSize,
        #[arg(long, default_value_t = 1)]
        pages: usize,
        #[arg(long)]
        json: bool,
    },
    /// Read a Claude child's own transcript, accounting, and ending.
    ///
    /// Emits tapes-child/11 under its parent session. The transcript's `locations` are the places the child's own recording shows, as show reports them.
    Child {
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// The exact child reference reported by lineage.
        #[arg(long)]
        reference: String,
        /// Maximum transcript turns to render; usage and ending cover the bounded source read.
        #[arg(long, default_value_t = 40)]
        tail: usize,
        /// Stream the child's whole recording instead of its bounded tail.
        /// Usage counts every turn and folds its counters from every record,
        /// and every record's native parent identity and agent id is checked;
        /// the transcript and ending keep only the newest --tail turns.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        #[arg(long)]
        json: bool,
    },
    /// Project typed tool calls and results from a session or selection.
    ///
    /// Pairing is exact within the bounded read; an unpaired event names which read boundary
    /// prevented a complete pair. Claude subagent count notes report failed
    /// directory enumeration instead of a count.
    Events {
        #[command(flatten)]
        selection: SessionQueryArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Return events on turns within the final N-turn ordinal window. The
        /// default is every turn the bounded reader reaches.
        #[arg(long)]
        tail: Option<usize>,
        /// Match the recorded tool name exactly. Repeatable.
        #[arg(long, visible_alias = "tool", value_name = "NAME")]
        name: Vec<String>,
        /// Match a case-insensitive substring of the recorded shell command,
        /// or serialized input for other tools. Uses complete retained input,
        /// including text beyond the argument preview, and keeps paired results.
        #[arg(long, value_name = "SUBSTRING")]
        command: Option<String>,
        /// Return tapes-events-selection/4 per-session call counts and partial-read
        /// status without event records. Explicit selections use this schema with
        /// nested tapes-events/16 objects when --count is absent.
        #[arg(long)]
        count: bool,
        /// Match the recorded tool call identifier exactly. Repeatable.
        #[arg(long, value_name = "ID")]
        call_id: Vec<String>,
        /// Match a declared or structured nested program exactly. Repeatable;
        /// this never aliases the recorded outer tool name.
        #[arg(long, value_name = "PROGRAM")]
        program: Vec<String>,
        /// Stream the whole recording instead of its bounded tail, writing
        /// each event as it is paired so memory follows the calls awaiting a
        /// result rather than the file; with --json the same tapes-events/16
        /// object is written event by event. The recording is read twice, the
        /// second read replaying the first; --tail, --name, --call-id, and
        /// --program, --tool, and --command select as they do over a bounded read. Installed Antigravity, Claude,
        /// Codex, and Pi sessions; OpenCode refuses, since its messages are
        /// updated in place and a second read may not repeat the first.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Render the versioned tapes-events/16 object as JSON. `turn_ordinal`
        /// names the source turn at the same coordinate printed by show;
        /// `ordinal` retains that coordinate for both call and result. Completed Codex
        /// CommandExecution events include integer `exit` when recorded; other
        /// events omit it without structured process status. Each read call
        /// includes its recorded path and range, outcome, and returned-text
        /// digest. Claude persisted-output results carry a reference-only file
        /// with a recorded size label and keep the preview as visible output.
        /// Optional content_sha256 names undecorated file bytes of the
        /// returned range only when the recorded format establishes them.
        /// Unknown formats and truncated output omit it. An unpaired event's `incomplete` is `no-result-in-read` when
        /// the read ended before a result, `call-before-read-bound` when a
        /// source bound can hide the call, or `call-not-recorded` when the read
        /// reached the recording's start and holds no call. A shell result
        /// carries `commits` when its call made or inspected any: each
        /// observation has `at`, `sha` (as printed or named), `subject` and
        /// `branch` when the output or the harness gave one, `created`,
        /// `found` (`git-operation`, `summary-line`, `chained-output` or
        /// `invocation`) and `call`; the result says `truncated` past 32
        /// observations and `created_unnamed` when a commit-creating command
        /// ran without failing and nothing names its commit. Inspections are
        /// the hex shas a command names as revisions, never shas a result
        /// merely prints. The top-level `commits` {kept, omitted,
        /// truncated_calls} appears when a cap dropped any. A result that changed
        /// files carries `edits`: observations with `path`, `op`, `added` and
        /// `removed` (the git reader's line digests, no line text), `source`
        /// {tool, shape} and `call`, `truncated` past 32 edits, `tree_movement`
        /// when a shell call moved the working tree and its recorded diff is no
        /// authored edit, `more_files`, and `unrecognized` when a shell call wrote
        /// files with no recorded diff. The top-level `edits` {kept, omitted,
        /// digests_omitted, truncated_calls, tree_movements, tree_movement_files,
        /// unrecognized} appears when any but `kept` is nonzero.
        #[arg(long)]
        json: bool,
        /// Publish each tool call's complete recorded argument text in
        /// `arguments.preview` instead of the 200-character prefix. Nothing
        /// else changes: `arguments.chars` still states the whole length, the
        /// object's members are the same, and so is its schema version. Apply
        /// it to a bounded read or to --full.
        #[arg(long)]
        full_arguments: bool,
    },
    /// List the parent, fork origin, and children a recording names.
    ///
    /// Reports each relative with the role, model, timestamps, and outcome the harness wrote.
    /// A relationship exists only where a record states it; nothing is
    /// inferred from directories, titles, or timestamps. A reference the
    /// store cannot resolve is kept and marked. A child is referred to, never
    /// absorbed: use `show` for an ordinary child session ID, or
    /// `child PARENT --reference CHILD` for a Claude subagent. A Claude
    /// subagent run in the background is stamped completed at the parent's
    /// latest task notification naming its `Agent` call, with the
    /// notification's status as its disposition and that record in `source`;
    /// a shell task's notification names no child. Where the parent's records
    /// state no end, because a plugin launched the subagent or the
    /// notification lies outside the read, the subagent is stamped completed
    /// from its own recording, citing its final record in `source`: whatever
    /// that record is when the subagent's meta record says it finished, and,
    /// for a plugin-launched one that takes no further input, an assistant
    /// record that stopped on `end_turn`. Known trailing
    /// housekeeping, including cost-state and system turn_duration/stop_hook_summary,
    /// is skipped; unknown records and read gaps do not establish completion. Otherwise
    /// it has no completion stamp, which does not say it is still running.
    /// Endings first inspect a 64 KiB tail and bounded opening, expanding to
    /// --read-bytes when no complete substantive tail record is available.
    /// Child counts enumerate transcript filenames without reading metadata.
    /// Child-ending opening and tail identity records must name the session
    /// that spawned the child, and a record that names an agent must name the
    /// child itself; missing or conflicting identity fails. A Claude session
    /// that continued another while a subagent ran keeps that subagent's
    /// recording as a link into the earlier session's subagent directory: the
    /// child is named with `carried_from`, the session it was spawned under,
    /// whose records it carries beside the later ones the continuing session
    /// wrote under its own id, and its consumption is that session's. A child
    /// whose records name a session its location does not explain fails.
    /// Only regular opened recording and
    /// metadata files supply evidence; FIFO reads never wait for a writer.
    /// Failed Claude subagent enumeration or a required child-ending read fails
    /// lineage with its source and I/O diagnostic. An absent subagent directory
    /// establishes no stored child transcripts. Codex candidate header probe
    /// failures appear in notes with their source and I/O diagnostic on bounded
    /// and full reads; an unreadable header does not establish absent relatives.
    Lineage {
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Stream the whole recording record by record instead of its bounded
        /// tail, naming every child reference and parent fact it holds, with
        /// memory following the references kept rather than the file.
        /// Installed Claude, Codex, Pi, OpenCode, and Antigravity sessions.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Render the versioned tapes-lineage/5 object as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Emit a payload-free per-turn timeline (optionally with --sizes).
    ///
    /// Uses the same selection, scope and read bounds as stats. On a partial
    /// bounded read, ordinals count from the start of the read window rather
    /// than session start; pass `--full` for whole-recording ordinals that
    /// match `show --turns`. Claude subagent count notes report failed
    /// enumeration instead of a count.
    Timeline {
        #[command(flatten)]
        query: SessionQueryArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Stream every turn of each selected installed recording instead of
        /// its bounded read, or read every turn within supplied input budgets.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Include per-turn text character counts, tool names, and artifact
        /// kinds alongside ordinal, kind, and timestamp so callers can size
        /// follow-up `show --turns` slices before loading full payloads.
        #[arg(long)]
        sizes: bool,
        /// Emit tapes-timeline/2: sessions containing records with ordinal,
        /// kind, and ts (plus optional chars, tool, and artifacts under
        /// --sizes), along with truncated, truncation, and notes. Missing
        /// timestamps are omitted. Human output is one line per turn, with `#`
        /// lines naming partial reads or notes when present.
        #[arg(long)]
        json: bool,
    },
    /// Count turns, tool durations, clock, tokens, and children.
    ///
    /// Counts what one session's recording holds: turns by kind beside the
    /// kinds its harness can record at all, tool calls
    /// by name with their paired durations and error counts, the recorded
    /// clock, the session's own token counters with the share of
    /// `input + cache_read + cache_write` its cache accounts for, the model
    /// and effort split its harness recorded, and the
    /// children its store names. Every figure is a count of records the
    /// harness wrote, and every total says what it covers: turn coverage is
    /// `read-window` when a source bound withheld turns, durations come from
    /// complete pairs only, and a cache ratio is a share of recorded token
    /// counts rather than of cost. A `completeness:` line after the token
    /// and cost lines names each incomplete counter's reasons. A model
    /// response is one source record —
    /// the model's text, its reasoning, or a tool call it made — and its
    /// duration is the interval from the previous turn's source record to its
    /// own, so a record that normalizes to several turns is one duration and
    /// a tool-result record is none; the distribution over those intervals is
    /// `assistant_turns_ms` with its count, median, p90, and max. Nothing is
    /// judged, ranked, or explained.
    /// A scope or listing filter selects multiple sessions and returns
    /// tapes-stats-summary/8: recorded tools grouped by harness and name,
    /// with per-session read coverage, pairing counts and failures, and per
    /// harness the recordable kinds no session read held. Child turns are
    /// excluded from parent totals. Failed Claude subagent enumeration or a
    /// required child-ending read fails single-session stats; a selection
    /// retains the failure for that session.
    Stats {
        #[command(flatten)]
        query: SessionQueryArgs,
        /// Gaps above this duration separate working stretches. Active time sums
        /// nonnegative timestamp gaps at or below it within the read coverage.
        #[arg(long, default_value = "45m", value_parser = parse_idle)]
        idle: i64,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        prices: PriceArgs,
        /// Stream the whole recording instead of its bounded tail, twice: the
        /// first read counts turns and observes tool events, and the second
        /// replays it to pair and count them, so memory follows the calls
        /// awaiting a result rather than the file. Counters and children are
        /// read from every record, so turn coverage is `session`. A selection
        /// streams each selected session the same way. Installed Antigravity, Claude,
        /// Codex, and Pi sessions; OpenCode refuses, since its messages are
        /// updated in place and a second read may not repeat the first.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Render the versioned tapes-stats/16 object, or tapes-stats-summary/8
        /// for a selection, as JSON. `warnings` names the limits of the read:
        /// `read-window`, `tail-window`, `kind-unknown`, `kind-undeclared` (a
        /// turn of a kind its harness declares it cannot record, so the
        /// declaration or the reader is wrong), `incomplete-pairs`, and
        /// `no-timestamps`. The median and p90 of `assistant_turns_ms` are the
        /// samples at rank ceil(count / 2) and ceil(count * 9 / 10). A
        /// selection none of whose sessions could be read still writes its
        /// report, then exits non-zero.
        #[arg(long)]
        json: bool,
    },
    /// Report token, cost, cache, model, and quota usage.
    ///
    /// Where quota went. A session named by id or reached with --latest
    /// answers that session as tapes-usage/17: its recorded tokens, cost, and
    /// turn counts, plus whatever else its harness recorded — a context
    /// window, a provider quota window, wall-clock durations, a per-model
    /// split, the price-relevant dimensions its requests recorded. --from,
    /// --to and --requests answer one span of that session in the same shape
    /// with a `span` object; spans and the remainder no span holds add up to
    /// the whole session within one accounting basis. --prices, TAPES_PRICES,
    /// or the config table merged over the fetched one add a
    /// `list_price_estimate` beside each harness-written cost. --window and
    /// --quota-window answer a selection's consumption inside a window of
    /// time, each session contributing its own span inside it. A scope or
    /// listing filter instead answers the whole selection as
    /// tapes-usage-summary/16, grouped by --by and summing each counter over
    /// the sessions that recorded it. Native tokens follow each harness's own
    /// convention and add only within it; the disjoint categories (uncached
    /// input, cache read, cache write by TTL, output) add across harnesses.
    /// The accounting basis and coverage decide whether figures may be
    /// summed; cost is the harness's own estimate, and quota is a separate
    /// fact about the account rather than these sessions. Claude subagent
    /// count notes report failed directory enumeration instead of a count.
    /// Every session's `measurement_coverage` counts, per native counter,
    /// the events its sum covers by whether each recorded the counter: the
    /// requests of a request sum, the one event of a harness-written total,
    /// the models of a Claude cost-state total. A counter some events lack
    /// is a known subtotal, never complete, and `measurement_incomplete`
    /// says how many recorded it; a summary adds the events of its sessions.
    /// A pi session's counters select its active branch and count usage on
    /// assistant requests, tool results, compactions, branch summaries, and
    /// usage entries. Every session's
    /// `measurement_completeness` names each incomplete counter with fixed
    /// reasons (a stopped or failed request, missing counters or prices, an
    /// unreadable record, which for OpenCode is a database message or part row
    /// that cannot be read (data that does not decode, a missing id or integer
    /// `time_created`, a part naming no message), an unrecognized record that
    /// carries its harness's
    /// usage fields, a read window), and every derived figure follows
    /// it: disjoint categories and their total, model splits, summaries,
    /// identity bounds, brief and stats. Text output prints the reasons
    /// too: a `completeness:` line per incomplete figure, `known subtotal;
    /// <reasons>` on a disjoint category, `total withheld:` naming what
    /// withheld a disjoint total, and the reasons in brackets on a summary
    /// row's counter and COST cells. A pi session's `consumption`
    /// sums every retained branch, each consumption event once, with
    /// per-counter measurement coverage for known
    /// subtotals, event split, observed identity (provider account namespace
    /// unestablished), and incompleteness. Consumption cost is absent when no
    /// counted event is priced; `cost_coverage` qualifies missing and unpriced
    /// events alongside the per-counter measurement counts. Its cost carries
    /// the same estimate kind and missing pricing basis as every other cost.
    /// Zero-written consumption events count as observations; assistant
    /// messages establish request counts. Fork parents retain complete native
    /// ids, including dots and underscores,
    /// within a 128-byte bound; recording paths and timestamp-prefixed basenames
    /// stay private. Other bare references, such as parent.jsonl, are ids.
    /// Sessions a recording relates form overlap groups within a summary: one
    /// declares the other as its fork origin or parent (Codex `forked_from_id`,
    /// Pi's parent header, OpenCode `fork_session_id` and `parent_id`), both
    /// are forks of the same source, selected or not, or both recorded the
    /// same request id or message uuid, which is how a Claude fork shows. An
    /// overlap group of two with consumption event keys adds by their exact
    /// union over the sessions' active branches; otherwise the summary
    /// withholds its exact totals,
    /// keeps `session_figures`, and reports per-counter `identity_bounds`
    /// within compatible accounting partitions, from the largest member of
    /// each group to the sum. An unmeasured or partial counter has no upper
    /// bound. `overlap.related` names each group, its evidence, and whether
    /// its union is exact. Sessions no evidence relates are summed, and
    /// `overlap.disjointness` says that is inferred from absent copy evidence,
    /// not established, or from sampled copy evidence when a long recording's
    /// id check kept only a sample of its ids, with `overlap.sampled` naming
    /// those sessions. `--family` instead answers one session and everything
    /// it caused as tapes-family-usage/3: the session, its subagents, the
    /// sessions that name a member in a `tapes-parent` launch marker in any
    /// harness, and with `--evidence` the sessions an evidence file launches
    /// from a member, and with `--continuations` the session it continued.
    Usage {
        #[command(flatten)]
        query: SessionQueryArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Group the summed sessions by this dimension. Repeatable and
        /// comma-separated; groups are keyed in the order given
        /// [default: harness,model]. `model` is the model id and `variant`
        /// the reasoning effort or tier qualifying it, so a session that
        /// recorded no variant is grouped under that absence. `session`
        /// groups each session alone, its key naming it as `session` and
        /// `session_harness` so sessions sharing an id in different harnesses
        /// are different groups, and `launch` by the interactive or
        /// headless launch its recording states. `parent` groups a session
        /// under the end of the chain of parents its recordings name: a Codex
        /// spawn's `parent_thread_id`, a declared fork origin (Codex, pi,
        /// OpenCode), a Claude subagent's parent, or the launcher a first
        /// prompt names on its first line as `tapes-parent:
        /// <harness>:<session-id>` (Claude, Codex, pi, OpenCode; `tapes guide
        /// launch` gives the exact form). A session that names none is its own group, and a
        /// parent the store of its harness does not hold is a group of its
        /// own under that id, never joined to a guessed one. A group's key
        /// names its root as `parent` and `parent_harness`, so roots sharing
        /// an id in different harnesses are different groups, and the table
        /// writes a session or root id more than one harness holds as
        /// `<harness>:<id>`. A launched session is never an
        /// overlap group with its launcher. A change view groups its rows by
        /// `commit`, `merge`, `agent`, `role`, `tier` and `session` alone
        /// [default: commit,agent,role]; `merge` keys a commit by the
        /// first-parent merge of the default branch that brought it, or by
        /// itself where it lies on that history, as a fast-forward leaves it.
        /// `<SESSION> --by commit` divides one session across the
        /// repository's commits, and `--window FROM..TO --by commit` a
        /// window's consumption; a summary refuses the change dimensions.
        #[arg(long, value_enum, value_name = "DIMENSION", value_delimiter = ',')]
        by: Vec<ByArg>,
        /// Stream one session's whole recording instead of its bounded tail:
        /// turns are counted as they stream, and tokens, cost, context window,
        /// quota, and model are folded from every record. Turns and a complete
        /// request-observation read cover the session; recorded-total
        /// accounting keeps its own epoch coverage, including `since-reset`,
        /// and Codex attribution reports its observation coverage separately.
        /// Codex attribution counts every usage record, and
        /// `attribution.outside_total` counts the requests the recorded total
        /// never moved for (a remote compaction, or a request no token count
        /// followed), with `outside_total_tokens` their sum, so the shares
        /// less those are the recorded total's movement. pi's active-branch coverage stays `read-window` when an unreadable
        /// record cuts the branch or follows its last entry, and its
        /// consumption covers the session with any unreadable record named
        /// under `incomplete`. Installed Antigravity, Claude, Codex, Pi, and OpenCode
        /// sessions; a selection refuses it.
        #[arg(long, conflicts_with_all = ["read_bytes", "by"])]
        full: bool,
        /// Retain a bounded recent suffix of Codex accounting observations.
        /// With no value, 200 rows are retained; the accepted range is 1..=10000.
        /// Rows are raw token observations, not guaranteed request identities,
        /// each with its own request counters restated as `disjoint`;
        /// source gaps are retained and counted once per distinct gap. Rows
        /// dropped by the row cap, the 8 MiB serialized budget, or their own
        /// size are counted under `omissions`; aggregates and attribution still
        /// cover the whole read.
        #[arg(
            long,
            value_name = "N",
            num_args = 0..=1,
            default_missing_value = "200",
            conflicts_with = "read_bytes"
        )]
        series: Option<Option<usize>>,
        /// Reconcile one Claude session's recorded total with its request
        /// observations, reading the parent and subagent recordings whole.
        /// The newest cost-state retains its tokens and dollar facts under
        /// recorded-total/session accounting. Requests deduplicate across a
        /// validated native family: children under the parent's subagents
        /// directory must positively witness matching native parent identity
        /// and name no agent but their own. A subagent carried over from the
        /// session that spawned it, which this one continued, belongs to that
        /// session's family and is named in a note here.
        /// Per-recording figures remain visible. Foreign, unvalidated or
        /// unenumerated children, and sources outside the family, withhold
        /// request-namespace and leave the union unestablished. Failed
        /// assistant records are unmeasured even without a usage object.
        /// Comparable counters retain signed recorded-minus-identified
        /// differences: zero reconciles, a negative value conflicts, and a
        /// surplus or incomplete measurement is a discrepancy. Resets,
        /// unresolved witnesses, missing counters or an unmatched frontier
        /// withhold differences. Child requests are ordered by time against
        /// the total's timestamp or, for a cost-state, which writes none, the
        /// newest parent record written before it; untimed or later child
        /// observations cannot contradict an earlier total. `unexplained`
        /// is measured against the family's requests.
        /// Each source names the revision, length and SHA-256 of its bytes.
        /// A source that could not be used carries `error` and an
        /// unenumerated family a note, each a session id and a fixed reason
        /// (foreign-identity, no-identity, source-unreadable-or-changed,
        /// subagents-unenumerated), never the underlying error text.
        #[arg(long, conflicts_with = "by")]
        reconcile: bool,
        /// Price one session with everything it caused, as
        /// tapes-family-usage/3: the session, its Claude subagents and Codex
        /// spawns, every session in any harness whose first prompt opens
        /// with a `tapes-parent: <harness>:<session-id>` line naming a member
        /// (recursively), and sessions that declare a member as their fork
        /// origin, and with --evidence the children an evidence file's lineage
        /// records launch from a member, each counted once by harness and id. A Claude request
        /// recorded under one id in a parent's and its subagent's recordings
        /// counts once. Rows per agent (`harness:model#effort`) and role
        /// (`lead`, `subagent`, `delegate`, `fork`), one row per session, and
        /// totals per accounting basis, priced with --prices; the part of a
        /// Claude recorded total no request of the family explains is
        /// reported apart as `unexplained`. Launched sessions are found by
        /// time: every session of every harness active since the family
        /// opened is listed, and only those that began inside a member's
        /// recorded interval have their opening records read for the marker.
        /// `search` reports what was listed and examined and what left it
        /// incomplete (listing bound, unavailable store, unreadable opening,
        /// member bound); a launched session that began outside every
        /// member's interval is not found by the search, though an evidence
        /// file that names it finds it by id. A member whose recording could not
        /// be read, or states no consumption, is listed under `withheld`
        /// with a fixed reason. Names one installed session by id, --latest
        /// or --title.
        #[arg(
            long,
            conflicts_with_all = ["by", "series", "reconcile", "event_keys", "from", "to", "requests", "window", "quota_window", "forecast", "allowance_rates", "full"]
        )]
        family: bool,
        /// With --family, follow a continued Claude session back to the
        /// session it carried over from, and add that session's family. A
        /// continuing recording opens with a `compact_boundary` record whose
        /// `logicalParentUuid` is the `uuid` of a record in the earlier
        /// recording, which no record names by session id; the link holds
        /// when exactly one recording beside the continuing one holds that
        /// record as its own, and otherwise `continuations` reports it as
        /// not-found or ambiguous and nothing is linked.
        #[arg(long, requires = "family")]
        continuations: bool,
        /// With --family, or in a change view, read a
        /// `tapes-attribution-evidence/1` file, or every `*.jsonl` file
        /// directly inside a directory. Repeatable. Under --family it adds
        /// the sessions its `lineage` records launch from a member.
        /// A child is looked up by harness and id in its harness's store,
        /// wherever its recording began, and joins as a `delegate` with link
        /// `evidence`, naming the file, producer, tier and the record's label
        /// and subject. A session whose own recording names a parent (a
        /// subagent directory, a spawn, a fork origin, a `tapes-parent`
        /// marker) is placed by its recording; a file fills only what
        /// recordings leave silent. Claims naming different parents for one
        /// session are reported under `evidence.conflicts` and the session
        /// counts once, under its recording's parent or else the first claimed
        /// parent that became a member. A child no installed store holds is
        /// listed under `evidence.unresolved` and adds nothing; a family
        /// counts `binding` and `event` records and uses none. In a change
        /// view a session a `binding` or `event` names is placed by those
        /// records alone, its work's part shared evenly among the commits
        /// the repository holds, each row keeping the work's `label`; work
        /// of which the repository holds no commit is `labelled`, apart and
        /// out of the rows' total. A named session whose work names a
        /// selected commit is looked up by id wherever its recording began;
        /// one no store holds is listed under `evidence.unresolved`. The
        /// descendants of a session records place inherit from it alone,
        /// and a `lineage` record makes its child a child of its parent
        /// where the child's recording names none. `evidence` reports the
        /// files, producers, records placed by kind, sessions looked up,
        /// `conflicts` (a session whose recording shows it creating a commit
        /// no record naming it binds it to; the records still place it) and
        /// `disagreements` (records naming different commits for one
        /// label). Nothing is read unless named: no default directory, no
        /// environment variable. A missing path, and a file whose first line
        /// is not a header of the schema, refuse. Malformed lines are
        /// reported with their line numbers and a fixed reason, never their
        /// text.
        #[arg(long = "evidence", value_name = "PATH")]
        evidence: Vec<PathBuf>,
        /// Retain a recent suffix of Pi consumption event keys. Default: 200;
        /// range: 1..=10000; serialized key budget: 8 MiB. Omitted identities
        /// are counted, while measurements cover the whole read. Provider
        /// account equality is unestablished. Recording coordinates are local;
        /// copy_of verifies a matching consumption entry in the named parent.
        /// Keys contain ids and digests, without recording paths or diagnostics,
        /// and cover every retained branch (selection: retained-branches).
        /// Copy coverage and conflicts qualify cross-recording equality.
        /// Unavailable key sources retain measurements and use a fixed reason.
        /// Each key carries its event's own measurement: disjoint token
        /// categories, cost with kind and coverage, and the reasons any is
        /// incomplete. A measurement is omitted with its key, carries no
        /// locator, and an unrecorded amount is absent, never zero. A union of
        /// two selections is exact only when every key of both is present and
        /// measured, no record carries usage outside the keys
        /// (unrecognized_usage), and the copies are verified; otherwise it is
        /// withheld and bounded. A partial price bounds only from below.
        #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "200", conflicts_with_all = ["read_bytes", "series"])]
        event_keys: Option<Option<usize>>,
        /// Answer the span of one session from this RFC 3339 instant: the
        /// counted requests at or after it and before --to, either bound
        /// open. The whole recording is streamed and each request placed by
        /// its own timestamp: a Claude request by its first record, a Codex
        /// request by its token count or, where the cumulative total never
        /// moved for it, by its usage record, a pi consumption event by its
        /// entry, an OpenCode assistant message by its creation time. The answer has
        /// the whole-session shape, its tokens, disjoint categories, cost,
        /// measurement coverage and completeness covering only the span, and
        /// adds `span`: the requested bounds, the `first` and `last` request
        /// placed (ordinal, timestamp, and the harness's request id where it
        /// records one), how many `requests` it placed, and the session's
        /// `session_requests`. Spans conserve: the span before an instant
        /// and the span from it add up to the whole session per counter,
        /// within one accounting basis, and requests no span holds form the
        /// remainder. A Codex span sums its requests (`summed-requests`): each
        /// token count's move of the cumulative total and the own usage of
        /// each request the total never moved for (a remote compaction), so
        /// its spans add up to the thread's total, `since-reset` where a
        /// counter restarted, while `usage --full` keeps the recorded total.
        /// A Claude cost-state or an OpenCode session
        /// total covers more than any span, so their spans sum requests and
        /// the recorded total is withheld with a note. A Claude span carries
        /// apart its share of the part of the newest total no request
        /// explains (`unexplained`): each cost-state's increase falls between
        /// the newest timestamped records before it and before the previous
        /// one, held whole by a span holding that interval (`bounded`) and
        /// prorated by the recording's records between the two totals the
        /// span holds where it cuts it (`estimated`, with its basis); an increase no record bounds, or any for a --requests
        /// span, stays with the remainder and is named `unplaced`. A pi span keeps the
        /// active-branch counters and the retained-branch `consumption`
        /// apart. A request
        /// without a usable timestamp is held by the remainder, and a record
        /// that cannot be placed for or against the span (an unreadable
        /// record, a failed attempt or unrecognized usage between requests)
        /// is counted under `unplaced`; each qualifies the span's
        /// completeness (unestablished-scope, unreadable-record,
        /// stopped-attempt, unrecognized-usage). Turn counts describe the
        /// whole read. A selection refuses span flags.
        #[arg(
            long,
            value_name = "RFC3339",
            value_parser = parse_instant,
            conflicts_with_all = ["by", "read_bytes", "series", "reconcile", "event_keys"]
        )]
        from: Option<Instant>,
        /// End the span before this RFC 3339 instant; see --from.
        #[arg(
            long,
            value_name = "RFC3339",
            value_parser = parse_instant,
            conflicts_with_all = ["by", "read_bytes", "series", "reconcile", "event_keys"]
        )]
        to: Option<Instant>,
        /// Answer the span of one session's counted requests FIRST..LAST,
        /// 1-based and inclusive in recording order, either end open (`3..`,
        /// `..5`). Counted requests are the ones the whole-session figure
        /// sums: Claude request ids, Codex token counts that advance the
        /// cumulative total and usage records it never moved for, pi
        /// consumption events counted once, OpenCode
        /// assistant messages. The answer is the one --from describes.
        #[arg(
            long,
            value_name = "FIRST..LAST",
            value_parser = parse_request_range,
            conflicts_with_all = ["by", "read_bytes", "series", "reconcile", "event_keys", "from", "to"]
        )]
        requests: Option<SpanBounds>,
        /// Answer the consumption inside a window of time, FROM..TO in RFC
        /// 3339 with either end open, over the sessions the scope and filters
        /// select. --since and --until select sessions by their newest
        /// activity; --window cuts consumption at its edges: every selected
        /// session with activity inside the window contributes only the span
        /// of its own requests inside it (the span `usage --from/--to` reads),
        /// read whole, so a session that straddles an edge contributes what it
        /// consumed inside and nothing else. A Claude parent's subagent
        /// recordings contribute their own spans as `<parent>::<agent>`, a
        /// subagent a continued session carries over contributing once, under
        /// the session that spawned it, a
        /// parent whose own records end before the window reached through
        /// subagent recordings written since it opened and since --since,
        /// kept under --since only when it or a subagent has recorded
        /// activity since it, under the other filters, --search over its own turns included,
        /// and beyond --limit. Shares sum to the window's figures under
        /// the summary's partitions and withholding, and a request a span
        /// cannot place qualifies its share as a span does. A Claude parent's
        /// share places the part of its recorded total its family's requests
        /// do not explain as a span places it (`unexplained`), and groups and
        /// the total add those parts apart from their tokens. Related sessions
        /// are never added by an exact union. `window` names the edges, how
        /// they were established
        /// (`requested`, `recorded`, `inferred`), and each session's share,
        /// largest first: its requests inside the window, its launch, its
        /// named `parent`, how its recording names it (`parent_evidence`:
        /// `subagent`, `spawn`, `fork-origin` or `declared-launch-parent`),
        /// the `root` its chain of parents ends at and that root's
        /// `root_harness`, and its disjoint categories. --limit still bounds how many sessions each
        /// harness lists. Each share, group and total also carries
        /// `allowance`: the percent of each quota window it spent, apportioned
        /// over the disjoint tokens each session spent between consecutive
        /// observations of the pool's used percent, among the sessions of the
        /// pool's own account and harness, an estimate with bounds for the
        /// observations' whole-percent rounding. A group or total holds each
        /// session once, by its harness and id, so each rise is apportioned
        /// once whatever the grouping; `window.allowance`
        /// shows each pool's observed rise and how it divides. Claude records
        /// no used percent, so its shares say so instead.
        #[arg(
            long,
            value_name = "FROM..TO",
            value_parser = parse_window,
            conflicts_with_all = ["session", "latest", "title", "occurrence", "full", "from", "to", "requests", "series", "reconcile", "event_keys"]
        )]
        window: Option<WindowBounds>,
        /// Answer the quota window holding an instant (`current`, or an RFC
        /// 3339 instant) as --window does, its edges taken from the
        /// recordings' own quota observations; requires --harness codex or
        /// --harness claude. Codex records each `rate_limits` window's reset
        /// and length, so its window is `recorded`. Claude records a limit
        /// only on a request it refused (`quotaLimits`), naming the limit and
        /// its reset but not its length, so its window, five hours or seven
        /// days by that name, is `inferred`. `current` takes the newest
        /// observation's window, or, once that window has reset, the one
        /// after it for the same length, which is `inferred`; an instant no
        /// observation's window or the one after it holds refuses, and the
        /// window is then read with --window. `window.quota` names the
        /// observation and the session whose recording holds it. Like
        /// --window it answers a selection: a session named by id,
        /// --latest or --title refuses it.
        #[arg(
            long,
            value_name = "current|RFC3339",
            value_parser = parse_quota_at,
            conflicts_with_all = ["window", "session", "latest", "title", "occurrence", "full", "from", "to", "requests", "series", "reconcile", "event_keys"],
            requires = "harness",
            group = "quota_reader"
        )]
        quota_window: Option<QuotaAt>,
        /// Which quota window --quota-window, --allowance-rates or --forecast
        /// reads: `primary`, Codex's short window and Claude's five-hour
        /// limit, or `secondary`, Codex's long window and Claude's seven-day
        /// limit.
        #[arg(long, value_enum, default_value = "primary", requires = "quota_reader")]
        quota: QuotaArg,
        /// Report allowance rates per lane instead of a summary: every
        /// completed session (last activity at least fifteen minutes before
        /// the read) with requests inside the lookback is a lane, its percent
        /// of the --quota window apportioned as a window read apportions it,
        /// grouped by --by (`model,variant` reads cost per model and effort)
        /// and by the `plan`, `limit` and `window_minutes` of the pools it
        /// was measured in, each group naming them, since a percent is of one
        /// capacity. The lookback is --window, else --since..--until. Each
        /// group gives
        /// lanes, percent per lane (median, p90 by nearest rank, max) over the
        /// lanes' estimates and their bounds, tokens per one percent by
        /// disjoint category (the tokens an interval of the lanes' pools
        /// holds over the percent apportioned on them: the estimate, and
        /// bounds from the percent's bounds), `uncovered_requests` (requests
        /// no interval held, on neither side of the rate), the median minutes
        /// from a lane's first to its last
        /// request, and `measured_over`, the first and last request measured,
        /// because rates drift with models and pricing. Percent per lane is
        /// given twice, each naming its `estimator`: `percent_per_lane` is
        /// `interval-apportioned`, the attribution a window read gives, and
        /// `smoothed_percent_per_lane` is `period-smoothed`, the lane's share
        /// of each window period's tokens times the period's rise, with
        /// bounds from the rounding of the observations that bound it, a
        /// steadier lane cost where whole-percent steps land on whichever
        /// lanes spent in them. A session either estimator gives a percent is
        /// a lane of both, so both sum to the same group total.
        /// `tokens_per_lane` gives the lanes' tokens. Claude lanes are left out with the reason: Claude records no used
        /// percent. Lanes are read from up to 10000 sessions per harness, or
        /// --limit's, taken in --sort order and then from the parents reached
        /// only through their subagents that --since keeps; `lanes_read`
        /// names that limit, the sessions it left out, and whether the
        /// listing reached it.
        #[arg(
            long,
            conflicts_with_all = ["session", "latest", "title", "occurrence", "full", "from", "to", "requests", "series", "reconcile", "event_keys", "quota_window", "prices"],
            group = "quota_reader"
        )]
        allowance_rates: bool,
        /// Forecast a planned lane mix against the --quota window of
        /// --harness, as tapes-allowance-forecast/2: MODEL[#VARIANT]=LANES,
        /// comma-separated (`gpt-6.1-sol#xhigh=2,gpt-6.1-sol#low=4`). The
        /// rates of --allowance-rates grouped by model and variant, over
        /// --window, else --since..--until, else the last 14 days, size each
        /// lane as its group's median lane tokens over the group's tokens
        /// per one percent, carrying the ratio's bounds. The window is the
        /// one the pools' newest observation is of, and its length is named
        /// and never assumed: only lanes measured in pools of its plan, its
        /// limit and its length size the plan. The newest observation gives the remaining
        /// percent (100 less its used percent, bounded by its rounding, or
        /// the whole window once its reported reset has passed) and the
        /// newest period's reset. The answer gives the mix's percent, whether
        /// it fits what is left (`yes`, `maybe`, `no`), the percent per
        /// minute with --concurrency lanes running (each lane's percent over
        /// its group's median duration), the minutes until the window is
        /// spent at that pace, and whether that falls before the reset. A
        /// bound the measurements leave open is absent. A model and variant
        /// with no measured lanes refuses, naming it; a Claude forecast
        /// refuses, since Claude records no used percent. `lanes_read` names
        /// the sessions the rates were read from, as --allowance-rates does.
        #[arg(
            long,
            value_name = "MODEL[#VARIANT]=LANES,...",
            value_parser = parse_forecast,
            conflicts_with_all = ["session", "latest", "title", "occurrence", "full", "from", "to", "requests", "series", "reconcile", "event_keys", "quota_window", "prices", "allowance_rates"],
            requires = "harness",
            group = "quota_reader"
        )]
        forecast: Option<ForecastPlan>,
        /// How many of the forecast's lanes run at once [default: all of
        /// them].
        #[arg(long, value_name = "N", requires = "forecast", value_parser = clap::value_parser!(u64).range(1..))]
        concurrency: Option<u64>,
        #[command(flatten)]
        change: Box<ChangeAsk>,
        /// Price the answer with this tapes-price-table/1, /2 or /3 file (`tapes
        /// guide price-tables` gives each format): each figure gains `list_price_estimate`
        /// beside any cost its harness wrote, never in its place. A /2 row may
        /// carry a long-context rate for the whole request above a prompt
        /// size, for the billing it names (per-token API billing unless it
        /// says otherwise), UTC time-of-day rates, limited to days of the
        /// week where a window names them, and an
        /// effective_from..effective_until window; those terms are priced
        /// request by request from the requests the read kept, and between
        /// their rates, with request-terms-unknown, where the figure's
        /// requests are not known one by one. A /3 table may add `[[plans]]`
        /// rules, each naming the billing a plan pays the terms of, over the
        /// built-in ones. The estimate's `billing` names the billing each
        /// recording establishes, its plan where known, and its evidence, a span
        /// or window share billed as its whole recording, unestablished
        /// where the whole recording establishes none, and a bounded read
        /// that leaves part of its recording unread unestablished, its
        /// evidence naming what the read window shows, or that it shows
        /// none: a subscription pays no term that names only `api` billing,
        /// as every built-in and fetched term does, and unestablished billing
        /// is priced between
        /// base and surcharged rates with billing-unestablished. A request no
        /// row is in effect for, or usage of no known time a row may not
        /// cover, is outside-validity. Without the flag the table is the file
        /// TAPES_PRICES names, else the config table
        /// $XDG_CONFIG_HOME/tapes/prices.toml (or ~/.config/tapes/prices.toml)
        /// merged over the fetched table $XDG_DATA_HOME/tapes/prices.toml (or
        /// ~/.local/share/tapes/prices.toml): a config row prices its id and
        /// aliases, and fetched rows price the rest. A table named here or by
        /// TAPES_PRICES is used alone, and refuses when missing or invalid; an
        /// invalid config table is reported on stderr and leaves the estimate
        /// absent, as no table does; an invalid fetched table, or one in
        /// another currency than the config table, is reported and left out.
        /// tapes ships no prices; `tapes prices update` fetches a table from
        /// the vendors' pages, and a pricing command refreshes it first unless
        /// --offline. Each served model's
        /// share is priced by its own row; a figure that names one model is
        /// that model's share whole, and one that names several, or whose
        /// uncertain attribution leaves part of it out of its model shares,
        /// is priced share by share from its recorded split; pi consumption
        /// is split by the model each event names, priced as the session
        /// figure is on the active branch alone and by that split with
        /// events on other branches, and every consumption event by the
        /// request at its own time. The
        /// estimate carries
        /// `kind: list-price-estimate`, the currency, an `amount` (or
        /// `at_least` and `at_most` where cache writes recorded no TTL), the
        /// table's schema, each row it used by `id`, `effective` date and
        /// `source`, and `measurement_completeness` over the priced
        /// categories (uncached_input, cache_read, cache_write, output): a
        /// counter the figure measured incompletely keeps its reasons, and
        /// unlisted-model, incomplete-attribution, missing-price,
        /// ttl-unrecorded, request-terms-unknown, billing-unestablished and
        /// outside-validity name what the table or the split could not price. It
        /// is absent when nothing could be priced. A summary adds estimates
        /// where its disjoint categories add and names why it withholds them
        /// under `list_price_withheld` (mixed-accounting,
        /// identity-unestablished, exact-union).
        #[arg(long, value_name = "FILE")]
        prices: Option<PathBuf>,
        /// Do not refresh the fetched price table before pricing, as
        /// TAPES_OFFLINE=1 does. Without it, and with neither --prices nor
        /// TAPES_PRICES, usage first runs `tapes prices update` under shorter
        /// time limits when the fetched table is absent or no source
        /// succeeded in 24 hours, at most once an hour. A source that fails
        /// is one stderr warning, `prices refreshed, except …` or `prices
        /// not refreshed (…)`, and never fails the command. --forecast and
        /// --allowance-rates price nothing and never refresh. Concurrent
        /// commands refresh once.
        #[arg(long)]
        offline: bool,
        /// Render the versioned tapes-usage/17 object, tapes-usage-summary/16
        /// for a selection, tapes-change-usage/4 for a change view, or
        /// tapes-family-usage/3 under --family, as JSON. `session.model_observation` says
        /// whether more than one model and effort was observed (`mixed`) and
        /// whether a gap, partial read or budget kept the split incomplete
        /// (`attribution_uncertain`); the session model is then only the latest
        /// selection, not the owner of the whole total. `disjoint` restates
        /// `tokens` as `uncached_input`, `cache_read`, `cache_write`
        /// (`ephemeral_5m`, `ephemeral_1h`, `ttl_unrecorded`), and `output`,
        /// with `reasoning` a share of output, under the native `convention`;
        /// `total` needs all four, and `missing` names what the counters do
        /// not determine. `requests` tallies Claude requests' recorded cache
        /// TTLs, service tier, speed, inference geo, and web search and fetch
        /// counts, with `missing` counting requests per unrecorded dimension.
        /// Compatible observations retain a dimension when a later record
        /// omits it. TTL splits must match the selected cache-write count;
        /// conflicting values are withheld and counted under `conflicting`.
        /// A Claude cost-state total, and each model's share of it, splits
        /// the cache writes its requests explain by the TTLs they recorded,
        /// wherever those writes are no more than its own, and holds the rest
        /// `ttl_unrecorded`. `unexplained`, beside `by_model`, names per model
        /// the part of the total its requests do not explain, kept apart from
        /// every figure summed from requests: `explained_by` is
        /// `session-requests`, or `family-requests` under --reconcile and in a
        /// window read, where subagent requests explain it too; a span or
        /// window figure adds its `placement`, `unplaced` and
        /// `unplaced_reasons`, and a summary adds its shares' parts.
        /// At most 16 TTL-count witnesses are held per request, with excess
        /// observations counted under `omitted_values`.
        /// A newest Claude cost-state below its request sum is set aside:
        /// accounting notes name the total and reason, while recorded_total
        /// retains its counters and dollar facts under its own accounting.
        /// Synthetic assistant records do not count as requests, and neither
        /// does a Claude record with no request id and every usage counter
        /// zero (a mirror row of work done elsewhere); a recording of only
        /// those notes it holds no consumption of its own. Positive failure
        /// evidence is counted separately with consumption unknown.
        /// Incoming session reports and direct aggregation inputs classify
        /// costs against their tokens. Session JSON retains cost_coverage.
        /// A written zero beside nonzero tokens is unpriced: cost is absent,
        /// cost_coverage is incomplete and counts zero-written requests when
        /// request evidence exists, otherwise cumulative observations.
        /// A mixed priced/unpriced sum is a known priced subtotal.
        /// A `cost` carries `kind: harness-calculated-estimate` and names
        /// `pricing_basis` missing. A summary keeps one `partitions` row per
        /// harness and accounting basis and coverage; a group or total whose
        /// counters span more than one of them sets `mixed_accounting: true`
        /// and omits `tokens` and `cost` rather than add incomparable
        /// figures. Its `disjoint` sums across harnesses, naming each
        /// `conventions` entry and counting `missing` sessions per category,
        /// and is omitted only where accounting basis or coverage differ.
        /// `accounting.selection`
        /// is `active-branch` where the counters sum one of several
        /// conversation paths; `consumption` then carries the
        /// `retained-branches` figure beside them.
        #[arg(long)]
        json: bool,
    },
    /// Summarize where a session stopped for continuation.
    ///
    /// Emits tapes-brief/14: where the work stopped, the working directory and the
    /// commit it sits on, the calls the read never saw a result for, the
    /// children whose outcome the store does not record, and a bounded tail
    /// of the exchange. It reads the recording alone and judges nothing —
    /// what a project's journal records about the same work is the other half
    /// of a continuation, and the caller joins them. Failed Claude subagent
    /// enumeration or a required child-ending read is reported as unavailable
    /// lineage, with the diagnostic; an empty child list proves nothing then.
    Brief {
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        read: ReadArgs,
        #[command(flatten)]
        prices: PriceArgs,
        /// Render this many of the session's newest operator and assistant
        /// turns, each cut at 600 characters. Every other kind of turn stays
        /// out of the tail.
        #[arg(long, value_name = "N", default_value_t = DEFAULT_BRIEF_TAIL)]
        tail: usize,
        /// Render the versioned tapes-brief/14 object as JSON. Each `in_flight`
        /// list holds at most 20 entries, with a note when the bound cut it.
        #[arg(long)]
        json: bool,
    },
    /// Freeze one session's working set into lane files.
    ///
    /// Writes DIR/workset.json as tapes-workset/1 and one lane file per lane,
    /// DIR/lanes/<lane-id>.md. A DIR that already holds workset.json or
    /// lanes/ is refused and left as it is. The root session and the
    /// relatives its own whole-recording lineage resolves (parent,
    /// forked-from session, children; one level, never a parent's parent or
    /// a child's children) are each read in full, one at a time, and cut into
    /// lanes: contiguous ranges of turn ordinals sized by the lane projection,
    /// the per-turn rendering a lane carries. The projection caps each turn's
    /// text at 16KiB for operator and assistant turns and 2KiB for every
    /// other kind, marking what it left out; lanes count the omitted bytes by
    /// kind and coverage totals them. A lane holds as many turns as fit in
    /// --lane-bytes and is never cut between turns of one source record, so
    /// file-byte ranges tile; a record or turn whose capped rendering alone
    /// exceeds the bound gets a lane of its own. A lane file holds a header naming the lane, its source and its
    /// turn range; a marked margin of read-only context, the last two
    /// operator turns earlier in the same source each with its first
    /// assistant reply (saying so when no operator turn precedes the lane);
    /// and a marked lane section whose body is exactly the lane's projected
    /// turns, `projected_bytes` long. Only lane-section turns are cited.
    /// A turn text line beginning with `## `, `=== `, `[… `, `tool: `,
    /// `artifact: ` or a backslash gains a leading backslash, so transcript
    /// text cannot forge a turn heading, a section marker, an omission
    /// marker, or a tool or artifact line.
    /// Each source is keyed `s0` (the root), `s1`, ...; a turn is cited
    /// `<key>#<ordinal>`, and a lane is `<key>-<n>` with its `file` relative
    /// to DIR. Each source records its
    /// locator, source length, revision and prefix digest where the read
    /// establishes them, a content digest (SHA-256 over each turn's whole
    /// rendering, with the turn count it covers), live state when the session-status authority reports
    /// one, its lanes with the file-byte range each covers where every turn
    /// carries a record span, and coverage: turns by kind, records decoded
    /// and skipped, bytes no turn covers, compaction boundaries and injected
    /// notices, unresolved lineage references, and failed child enumeration
    /// with its diagnostic. A figure the source cannot supply is omitted. A
    /// relative that cannot be read is listed with its diagnostic and no
    /// lanes or lane files; only an unreadable root fails. Installed
    /// recordings only.
    Workset {
        #[command(flatten)]
        selection: SelectionArgs,
        /// Directory to write workset.json and lanes/ into; created when
        /// missing, refused when it already holds either.
        #[arg(long, value_name = "DIR")]
        bundle: PathBuf,
        /// Upper bound on one lane's projected bytes, from 8KiB to 4MiB.
        #[arg(
            long,
            value_name = "BYTES",
            default_value_t = ByteSize::new(agent_tapes_core::workset::DEFAULT_LANE_BYTES)
        )]
        lane_bytes: ByteSize,
    },
    /// Check a frozen workset against its sources and resolve cited refs.
    ///
    /// Emits tapes-locate/1. Each source is re-opened the way the workset read it (a Claude child through its
    /// root) and replayed pinned to its frozen length, revision and prefix
    /// digest where it has a file, with its content digest recomputed over
    /// the frozen turns, one pass per source serving every reference into
    /// it. A source is `unchanged`; `grown` when content was appended after
    /// frozen content that still matches; `changed` when it is shorter, its
    /// frozen prefix or frozen content differs, or it has neither to
    /// compare; or `unreadable`, with its diagnostic. The workset is
    /// `stale` when any source is `changed`. With --refs, each line of FILE
    /// is a JSON object whose `ref` is `<key>#<ordinal>` and whose optional
    /// `lane` is a lane id; other fields are ignored. Each reference is
    /// `resolved` (kind, origin, timestamp, the lane holding it, and its
    /// record reference), `unknown` (no such key, or past the frozen turn
    /// count, even in a grown source), `outside-lane` (not in the cited lane;
    /// a margin turn always is), or `source-changed`; a blank, non-JSON or
    /// `ref`-less line is `malformed`, by line number. Exit 0 whenever the
    /// report is produced; a missing or unparseable workset.json or an
    /// unreadable refs file exits 1.
    Locate {
        /// The bundle directory `tapes workset` wrote.
        #[arg(long, value_name = "DIR")]
        workset: PathBuf,
        /// JSON lines of cited references; at most 100000, each line at most
        /// 64KiB.
        #[arg(long, value_name = "FILE")]
        refs: Option<PathBuf>,
        /// Return each resolved turn's whole projected text, without the
        /// lane projection's per-kind cap, up to this many bytes (at most
        /// 1MiB; 16MiB across the report). 0 returns no text.
        #[arg(long, value_name = "BYTES", default_value_t = ByteSize::new(0))]
        text_bytes: ByteSize,
        /// Render the versioned tapes-locate/1 object as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Report what each session in a selection ends on.
    ///
    /// One bounded record each, as tapes-endings/10, including a session's recognized launch mode when one
    /// was recorded. The selection uses the flags `list` and `export` take,
    /// applied before any transcript is opened; each selected session then
    /// costs one bounded read of its newest turns and one lineage read. Every
    /// fact rests on the normalized turn kinds and typed tool events of the
    /// turns that were read, never on their text: an unanswered request, a
    /// harness command or notice recorded last, a call the read never saw a
    /// result for, results no turn narrates, a closing assistant turn. What
    /// the read left unestablished is named beside them, and `source` is the
    /// coordinate to write down when filing a follow-up. The report infers no
    /// reason for an ending and labels no session complete. Failed Claude
    /// subagent enumeration or a required child-ending read leaves lineage
    /// uninspected and retains its diagnostic.
    Endings {
        /// Restrict results to one harness.
        #[arg(long)]
        harness: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Take at most this many sessions from each harness [default: 20].
        #[arg(long)]
        limit: Option<usize>,
        /// Match case-insensitively against the full model identity, `id` or
        /// `id (variant)`. Sessions without a model never match.
        #[arg(long, value_name = "SUBSTRING")]
        model: Option<String>,
        /// Keep sessions the harness records as interactive or headless.
        /// Pi records one only with `tapes install pi`, OpenCode with `tapes install opencode`, and
        /// sessions without a recognized marker never match.
        #[arg(long, value_enum, value_name = "MODE")]
        launch: Option<LaunchArg>,
        /// Match case-insensitively against the recorded directory path.
        /// Sessions without a directory never match.
        #[arg(long, value_name = "SUBSTRING")]
        directory: Option<String>,
        /// Keep sessions whose newest recorded activity, `last_activity_at`,
        /// is at or after this timestamp. RFC 3339 timestamps with an offset
        /// and bare YYYY-MM-DD dates are accepted.
        #[arg(long, value_name = "TIMESTAMP", value_parser = agent_tapes_core::parse_activity_timestamp)]
        since: Option<agent_tapes_core::ActivityTimestamp>,
        /// Keep sessions whose newest recorded activity, `last_activity_at`,
        /// is before this timestamp. RFC 3339 timestamps with an offset and
        /// bare YYYY-MM-DD dates are accepted.
        #[arg(long, value_name = "TIMESTAMP", value_parser = agent_tapes_core::parse_activity_timestamp)]
        until: Option<agent_tapes_core::ActivityTimestamp>,
        /// Order the selection by `last_activity_at` before --limit takes from
        /// it: newest first by default, or oldest first.
        #[arg(long, value_enum, value_name = "ORDER", default_value_t = SortArg::Newest)]
        sort: SortArg,
        /// Match case-insensitively against the last 32 normalized turns in
        /// each candidate session. The fixed tail keeps the selection bounded;
        /// a match outside it is not considered.
        #[arg(long, value_name = "SUBSTRING")]
        search: Option<String>,
        #[command(flatten)]
        input: InputArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Read this many of each session's newest turns. The window bounds
        /// the structural read and the optional text tail alike; a window that
        /// omitted turns is reported as `tail-window`.
        #[arg(long, value_name = "N", default_value_t = DEFAULT_ENDINGS_TAIL)]
        tail: usize,
        /// Include the bounded text of each read operator and assistant turn,
        /// cut at 400 characters. The harness's own commands, notices, and
        /// attached context stay out of it.
        #[arg(long)]
        text: bool,
        /// Render the versioned tapes-endings/10 object as JSON. An ending's
        /// `source.coverage` is `read-window` when a source bound withheld
        /// turns, `window` when only the --tail window omitted any, and
        /// `session` otherwise.
        #[arg(long)]
        json: bool,
    },
    /// Export sessions as .context.md, .json, and .trace.md bundles.
    ///
    /// One session by id or `--latest`, or every session a selection holds: the listing flags, including `--launch`,
    /// choose the same set
    /// `list` would return, in the same order, and a `manifest.json` beside
    /// the bundles records that selection and every bundle it produced. Each
    /// session keeps its own bundle, bounded unless --full reads it whole; a
    /// session whose store cannot be read is recorded in the manifest's
    /// `failed` and does not stop the run, which fails only when every
    /// selected session did.
    ///
    /// A bundle's files are fixed views of one read: `.context.md` holds the
    /// exchange, as `show --exchange` returns it; `.json` and `.trace.md` hold
    /// every turn, and `.json` also holds the paired tool `events`. --only,
    /// --omit, and --origin narrow all three; the JSON and trace count omitted
    /// turns by kind under `projection`. Claude subagent count notes report
    /// failed directory enumeration instead of a count.
    #[command(group(clap::ArgGroup::new("export_selection")
        .args(["session", "latest", "title", "occurrence", "input", "native_store", "here", "project", "global", "harness", "model", "launch", "directory", "since", "until", "search"])
        .required(true).multiple(true)))]
    Export {
        #[command(flatten)]
        query: SessionQueryArgs,
        #[command(flatten)]
        read: ReadArgs,
        /// Directory for the exported bundles and their manifest.
        #[arg(long)]
        bundle: Option<PathBuf>,
        #[command(flatten)]
        kinds: TurnKindArgs,
        /// Read each whole recording instead of its bounded tail. The
        /// recording is streamed twice, first writing the JSON turns and then,
        /// replaying the first read, pairing tool events and writing the
        /// Markdown files, so memory follows one record rather than the file.
        /// Installed Antigravity, Claude, Codex, and Pi recordings; OpenCode refuses it by
        /// name, as a bulk export records under `failed`.
        #[arg(long, conflicts_with = "read_bytes")]
        full: bool,
        /// Export from a named replica over ssh: the replica runs its own
        /// tapes with the same arguments and writes the bundles on its own
        /// filesystem, and this command prints their paths as
        /// `destination:path`, which `scp` and `rsync` accept. Every path in
        /// the arguments, `--bundle` included, names the replica's own
        /// filesystem. A replica that cannot answer refuses with the cause and
        /// the destination.
        #[arg(long, value_name = "SSH-DESTINATION", conflicts_with = "input")]
        remote: Option<String>,
        /// Beside each supplied conversation's bundle, copy the source bytes
        /// behind it into `<bundle>.evidence/`: the conversation record's own
        /// span (a standalone object or a collection record) and each associated
        /// report's whole member, byte for byte and
        /// named by their SHA-256, with a tapes-evidence/2 manifest naming
        /// the input's length and digest, each file's member, size, CRC, and
        /// span, whether the input could hold associated reports at all, and
        /// what could not be copied. Reports come out of the supplied
        /// directory or archive holding the conversation. Supplied inputs
        /// only; multi-file COS directories refuse `--evidence`.
        #[arg(long, conflicts_with = "full")]
        evidence: bool,
    },
    /// Install a pi or opencode integration that records launch mode.
    ///
    /// `pi` writes tapes' pi extension, which records the
    /// launch mode of every session pi opens afterwards, into
    /// `$PI_CODING_AGENT_DIR/extensions` (default `~/.pi/agent/extensions`).
    /// `opencode` writes a plugin into `$OPENCODE_CONFIG_DIR/plugins`, or
    /// `$XDG_CONFIG_HOME/opencode/plugins` (default `~/.config/opencode/plugins`).
    /// A file there that tapes does not manage is refused.
    Install {
        #[arg(value_enum)]
        harness: IntegrationArg,
    },
    /// Remove a tapes-managed pi or opencode integration.
    ///
    /// Refuses a file tapes does not manage. Sessions already recorded keep their launch entries.
    Uninstall {
        #[arg(value_enum)]
        harness: IntegrationArg,
    },
    /// Fetch published vendor price tables and inspect configured tables.
    ///
    /// tapes ships no prices.
    Prices {
        #[command(subcommand)]
        command: prices::PricesCommand,
    },
    /// Stream raw objects, conversations, messages, and assets under `tapes-intake/1`.
    ///
    /// Use `--describe` to inspect supported intake contracts and projection profiles
    /// without opening any input. Pass `--input PATH` to emit a single-pass stream of
    /// JSON lines interleaved with exact length-prefixed raw byte frames.
    Intake {
        /// Print supported intake contracts and projection profiles as JSON and exit.
        #[arg(long, conflicts_with = "input")]
        describe: bool,
        /// One or more files, directories, or ZIP archives to stream.
        #[arg(long = "input", value_name = "PATH")]
        input: Vec<PathBuf>,
        /// Detect the supplied format structurally, or require one format explicitly.
        #[arg(long, value_enum, default_value_t = InputFormatArg::Auto)]
        input_format: InputFormatArg,
        /// Intake wire contract to emit (currently `tapes-intake/1`).
        #[arg(long, default_value = agent_tapes_core::intake::wire::INTAKE_CONTRACT_V1, value_name = "CONTRACT")]
        contract: String,
        /// Optional caller-declared scope recorded in the `open` header.
        #[arg(long, value_name = "SCOPE")]
        source_scope: Option<String>,
        /// Optional safeguard bound per single record (`unlimited` by default).
        #[arg(long, default_value_t = ByteBound::Unlimited, value_name = "BYTES|unlimited")]
        max_record_bytes: ByteBound,
        /// Optional safeguard bound on total source bytes scanned (`unlimited` by default).
        #[arg(long, default_value_t = ByteBound::Unlimited, value_name = "BYTES|unlimited")]
        scan_bytes: ByteBound,
        /// Optional safeguard bound on total decoded bytes read (`unlimited` by default).
        #[arg(long, default_value_t = ByteBound::Unlimited, value_name = "BYTES|unlimited")]
        decoded_bytes: ByteBound,
    },
    /// Print the guide's topic index, one topic, or search guide and help.
    ///
    /// Bare `tapes` prints the map that names the topics. Reads no session and no store.
    Guide {
        /// The topic to print. Without one, the index of topics.
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(guide::topic_names()), conflicts_with_all = ["all", "search"])]
        topic: Option<String>,
        /// Print every topic at once. The result is long: ask for it only
        /// when one topic at a time will not do.
        #[arg(long, conflicts_with = "search")]
        all: bool,
        /// List the topics and command helps that mention TEXT, each with
        /// its first matching lines. The match is literal and ignores case,
        /// and TEXT may look like a flag.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        search: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_session_command_accepts_a_harness_with_an_id() {
        use clap::Parser;
        for command in [
            "show",
            "page",
            "history-search",
            "metadata",
            "child",
            "events",
            "lineage",
            "brief",
            "usage",
            "stats",
            "export",
            "capture",
        ] {
            let mut args = vec!["tapes", command, "synthetic-prefix", "--harness", "claude"];
            if command == "child" {
                args.extend(["--reference", "synthetic-child"]);
            }
            if command == "history-search" {
                args.extend(["--search", "synthetic"]);
            }
            assert!(super::Cli::try_parse_from(args).is_ok(), "{command}");
        }
    }
}
