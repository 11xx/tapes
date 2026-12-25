use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use super::claude_trailing_kind;
use super::turns::{envelope_text, request_blob};
use crate::backend::{read_recording, timestamp};
use crate::lineage::SourceRef;
use crate::model::Session;

/// Count transcript filenames only when the entire child directory is
/// readable: those that belong to the session, and those carried over from
/// another.
pub(super) fn subagent_transcript_count(path: &Path) -> Result<(usize, usize)> {
    let session = session_stem(path)?;
    let (mut own, mut carried) = (0, 0);
    visit_subagent_transcripts(path, |_, transcript| {
        if carried_from(&session, &transcript).is_some() {
            carried += 1;
        } else {
            own += 1;
        }
    })?;
    Ok((own, carried))
}

/// The name Claude records a subagent spawn under.
const AGENT_TOOL: &str = "Agent";
/// The status a launch record carries for a subagent still running. Every
/// other status is an ending.
const AGENT_LAUNCHED: &str = "async_launched";

/// What a spawn call in the parent said, and what its result reported. Claude
/// writes the call as an `Agent` tool use and the outcome as a `toolUseResult`
/// object beside the matching tool result, so the tool-use id is the join.
#[derive(Default)]
pub(super) struct AgentCall {
    pub(super) role: Option<String>,
    pub(super) spawned_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) call_record: Option<String>,
    pub(super) agent_id: Option<String>,
    pub(super) agent_type: Option<String>,
    pub(super) model: Option<String>,
    pub(super) disposition: Option<String>,
    pub(super) completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(super) result_record: Option<String>,
    pub(super) stop_record: Option<String>,
}

impl AgentCall {
    pub(super) fn sources(&self) -> Vec<SourceRef> {
        [&self.call_record, &self.result_record, &self.stop_record]
            .into_iter()
            .flatten()
            .map(|native_id| SourceRef::Record {
                native_id: native_id.clone(),
            })
            .collect()
    }

    /// The call's child stopped as a task notification says, unless the call
    /// already ended later.
    pub(super) fn stop(&mut self, stop: TaskStop) {
        if self.completed_at.is_some_and(|ended| ended > stop.at) {
            return;
        }
        self.completed_at = Some(stop.at);
        self.disposition = stop.status.or(self.disposition.take());
        self.stop_record = stop.record;
    }
}

/// A background task's stop, as the parent's recording states it in a task
/// notification: Claude writes one each time the task stops, naming the tool
/// call that launched it.
pub(super) struct TaskStop {
    status: Option<String>,
    at: chrono::DateTime<chrono::Utc>,
    record: Option<String>,
}

/// The tool call a task notification names and the stop it states. Claude
/// carries a notification into the conversation on a queued-command
/// attachment or on a user record of task-notification origin; the queue
/// operations beside them name no record and repeat the attachment.
fn task_stop(value: &Value) -> Option<(String, TaskStop)> {
    let text = match value["type"].as_str()? {
        "attachment"
            if value["attachment"]["type"] == "queued_command"
                && value["attachment"]["commandMode"] == "task-notification" =>
        {
            value["attachment"]["prompt"].as_str()?
        }
        "user" if value["origin"]["kind"] == "task-notification" => {
            envelope_text(&value["message"]["content"])?
        }
        _ => return None,
    };
    let body = text.trim_start().strip_prefix("<task-notification>")?;
    let element = |tag: &str| {
        let (_, rest) = body.split_once(&format!("<{tag}>"))?;
        let (inner, _) = rest.split_once(&format!("</{tag}>"))?;
        Some(inner.trim().to_owned())
    };
    let stop = TaskStop {
        status: element("status"),
        at: timestamp(&value["timestamp"])?,
        record: value["uuid"].as_str().map(str::to_owned),
    };
    Some((element("tool-use-id")?, stop))
}

/// A subagent transcript beside the parent's recording, and the meta record
/// Claude writes next to it.
pub(super) struct SubagentFile {
    pub(super) metadata_note: Option<String>,
    pub(super) agent_id: String,
    pub(super) transcript: PathBuf,
    pub(super) meta: PathBuf,
    pub(super) tool_use_id: Option<String>,
    pub(super) agent_type: Option<String>,
    pub(super) model: Option<String>,
    /// A plugin launched this subagent and nothing answers it afterwards, so
    /// the parent records no `Agent` call for it and its own recording is the
    /// only statement of where it ended.
    pub(super) plugin_steered: bool,
    /// The meta record says the subagent finished, which holds even where its
    /// recording stops mid-turn, and where the parent's statement of its end
    /// lies outside what was read.
    pub(super) finished: bool,
    /// The session the subagent was spawned under, where its recording is
    /// carried over from another session.
    pub(super) carried_from: Option<String>,
}

/// The agent calls a Claude recording holds, keyed by tool-use id, and the
/// latest task notification naming each tool call, folded one record at a
/// time.
#[derive(Default)]
pub(super) struct AgentCalls {
    pub(super) calls: HashMap<String, AgentCall>,
    pub(super) stops: HashMap<String, TaskStop>,
}

impl AgentCalls {
    pub(super) fn observe(&mut self, value: &Value) {
        if request_blob(value) {
            return;
        }
        if let Some((call_id, stop)) = task_stop(value) {
            self.stops.insert(call_id, stop);
            return;
        }
        let ts = timestamp(&value["timestamp"]);
        let record = value["uuid"].as_str().map(str::to_owned);
        for block in value["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") if block["name"] == AGENT_TOOL => {
                    let Some(call_id) = block["id"].as_str() else {
                        continue;
                    };
                    let call = self.calls.entry(call_id.to_owned()).or_default();
                    call.role = block["input"]["subagent_type"]
                        .as_str()
                        .map(str::to_owned)
                        .or(call.role.take());
                    call.spawned_at = ts;
                    call.call_record = record.clone();
                }
                Some("tool_result") => {
                    let Some(call_id) = block["tool_use_id"].as_str() else {
                        continue;
                    };
                    let Some(outcome) = tool_use_result(value) else {
                        continue;
                    };
                    // Claude writes a `toolUseResult` beside every tool's
                    // result, so a result belongs to an agent only when its
                    // call was an `Agent` or the payload names an agent
                    // itself — which is how a spawn behind the read bound is
                    // still recognized.
                    if !self.calls.contains_key(call_id) && outcome["agentId"].as_str().is_none() {
                        continue;
                    }
                    let call = self.calls.entry(call_id.to_owned()).or_default();
                    let status = outcome["status"].as_str();
                    call.agent_id = outcome["agentId"]
                        .as_str()
                        .map(str::to_owned)
                        .or(call.agent_id.take());
                    call.agent_type = outcome["agentType"]
                        .as_str()
                        .map(str::to_owned)
                        .or(call.agent_type.take());
                    call.model = outcome["resolvedModel"]
                        .as_str()
                        .map(str::to_owned)
                        .or(call.model.take());
                    call.disposition = status.map(str::to_owned).or(call.disposition.take());
                    if status.is_some_and(|status| status != AGENT_LAUNCHED) {
                        call.completed_at = ts;
                    }
                    call.result_record = record.clone();
                }
                _ => {}
            }
        }
    }
}

/// Claude writes the tool result's own payload beside the record, as an
/// object or as the JSON text of one.
fn tool_use_result(value: &Value) -> Option<Value> {
    match value.get("toolUseResult")? {
        Value::Object(object) => Some(Value::Object(object.clone())),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}

/// A record in a subagent's recording that names an agent names the one the
/// recording belongs to. Records that name none carry no claim.
pub(super) fn check_child_agent(value: &Value, reference: &str) -> Result<()> {
    match value.get("agentId") {
        Some(id) if id.as_str() != Some(reference) => {
            anyhow::bail!("child recording contains a different or invalid native child ID")
        }
        _ => Ok(()),
    }
}

/// Whether `id` can name a Claude session directory: a single path component
/// of letters, digits, hyphens and underscores.
pub(super) fn session_component(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The session a subagent recording kept under `parent_id` was spawned
/// under, where that is another session. Claude carries a subagent still
/// running when a session continues into a new one by linking the new
/// session's `subagents/agent-<id>.jsonl` to the recording of the same name
/// under the earlier session's own `subagents/`.
pub(super) fn carried_from(parent_id: &str, transcript: &Path) -> Option<String> {
    if !fs::symlink_metadata(transcript).ok()?.is_symlink() {
        return None;
    }
    let target = transcript.canonicalize().ok()?;
    let directory = target.parent()?;
    if directory.file_name()? != "subagents" || target.file_name() != transcript.file_name() {
        return None;
    }
    let owner = directory.parent()?.file_name()?.to_str()?;
    (owner != parent_id && session_component(owner)).then(|| owner.to_owned())
}

/// Whether `session`'s own `subagents/` links to `transcript`'s recording:
/// the session continued the one the subagent was spawned under and carries
/// it.
fn carries(session: &str, transcript: &Path) -> bool {
    if !session_component(session) {
        return false;
    }
    let Ok(target) = transcript.canonicalize() else {
        return false;
    };
    let (Some(name), Some(project)) = (
        target.file_name(),
        target
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent),
    ) else {
        return false;
    };
    let link = project.join(session).join("subagents").join(name);
    fs::symlink_metadata(&link).is_ok_and(|metadata| metadata.is_symlink())
        && link.canonicalize().is_ok_and(|resolved| resolved == target)
}

/// The sessions a subagent recording's identity records may name. Its owner,
/// the session that spawned it, is the parent it is kept under, or the
/// session it is carried over from. A session that continued the owner
/// while the subagent ran writes the subagent's later records under its own
/// id, and is admitted only where its `subagents/` links to this recording.
pub(super) struct ChildIdentity {
    owner: String,
    transcript: PathBuf,
    continuing: Vec<String>,
}

impl ChildIdentity {
    pub(super) fn new(parent_id: &str, transcript: &Path) -> Self {
        Self {
            owner: carried_from(parent_id, transcript).unwrap_or_else(|| parent_id.to_owned()),
            transcript: transcript.to_owned(),
            continuing: Vec::new(),
        }
    }

    /// Whether a record names the owner, or `None` where it names a session
    /// the recording's location does not admit.
    pub(super) fn admits(&mut self, value: &Value) -> Option<bool> {
        let Some(id) = value.get("sessionId") else {
            return Some(false);
        };
        let id = id.as_str()?;
        if id == self.owner {
            return Some(true);
        }
        if self.continuing.iter().any(|known| known == id) {
            return Some(false);
        }
        carries(id, &self.transcript).then(|| {
            self.continuing.push(id.to_owned());
            false
        })
    }

    /// As [`Self::admits`], refusing a record that names a session the
    /// location does not admit.
    pub(super) fn check(&mut self, value: &Value) -> Result<bool> {
        self.admits(value).ok_or_else(|| {
            anyhow!("child recording contains a different or invalid native parent ID")
        })
    }
}

/// How a Claude session's records must name it: a session by its own id, and
/// a subagent read as `<parent>::<agent>` as its [`ChildIdentity`] admits.
pub(super) enum RecordIdentity {
    Session(String),
    Child(ChildIdentity),
}

impl RecordIdentity {
    pub(super) fn of(session: &Session) -> Self {
        match (
            session.id.split_once("::"),
            crate::backend::session_file_path(session),
        ) {
            (Some((parent, _)), Some(path)) => Self::Child(ChildIdentity::new(parent, path)),
            _ => Self::Session(session.id.clone()),
        }
    }

    pub(super) fn check(&mut self, value: &Value) -> Result<bool> {
        match self {
            Self::Session(id) => crate::backend::validate_native_identity(value, "claude", id),
            Self::Child(identity) => identity.admits(value).ok_or_else(|| {
                anyhow!("claude recording contains a different or invalid native session ID")
            }),
        }
    }
}

/// Where a subagent's own recording ends its turn.
pub(super) struct ChildEnding {
    pub(super) at: chrono::DateTime<chrono::Utc>,
    /// The identifier Claude wrote on the ending record.
    pub(super) record: Option<String>,
}

/// The ending a subagent's recording states: its final conversation record is
/// an assistant record that stopped on `end_turn`, or, when its meta record says
/// it finished, whatever its final conversation record is. Housekeeping records
/// Claude appends after the conversation do not reopen it. A recording whose
/// final line cannot be parsed, whose final record lies outside the read bound,
/// or whose ending carries no timestamp states no ending. The opening and tail
/// must name the child's owner, every identity record in them must be one its
/// [`ChildIdentity`] admits, and no record in either may name another agent.
/// Identity and I/O failures are errors.
pub(super) fn child_ending(
    path: &Path,
    identity: &mut ChildIdentity,
    reference: &str,
    finished: bool,
    read_bytes: u64,
) -> Result<Option<ChildEnding>> {
    let recording = child_ending_recording(path, read_bytes)
        .with_context(|| format!("Subagent ending {} unavailable", path.display()))?;
    let mut identified = false;
    for value in recording.opening().iter().chain(&recording.tail.values) {
        identified |= identity.check(value)?;
        check_child_agent(value, reference)?;
    }
    if !identified {
        anyhow::bail!("child recording has no native parent identity evidence");
    }
    let read = &recording.tail;
    let Some((index, last)) = read
        .values
        .iter()
        .enumerate()
        .rev()
        .find(|(_, value)| !child_housekeeping(value))
    else {
        return Ok(None);
    };
    if read
        .gaps
        .iter()
        .any(|gap| gap.span.start >= read.spans[index].end)
    {
        return Ok(None);
    }
    if !finished && (last["type"] != "assistant" || last["message"]["stop_reason"] != "end_turn") {
        return Ok(None);
    }
    Ok(timestamp(&last["timestamp"]).map(|at| ChildEnding {
        at,
        record: last["uuid"].as_str().map(str::to_owned),
    }))
}

/// A record Claude appends to a subagent's recording after its turn: the
/// session's housekeeping, and the snapshot of the prompt the turn ran with.
fn child_housekeeping(value: &Value) -> bool {
    claude_trailing_kind(value).is_some()
        || value["type"] == "attachment" && value["attachment"]["type"] == "prompt_snapshot"
}

fn child_ending_recording(path: &Path, read_bytes: u64) -> Result<crate::backend::Recording> {
    const ENDING_BYTES: u64 = 64 * 1024;
    let recording = read_recording(path, read_bytes.min(ENDING_BYTES))?;
    if read_bytes > ENDING_BYTES
        && recording.tail.truncated
        && !recording
            .tail
            .values
            .iter()
            .any(|value| !child_housekeeping(value))
    {
        return read_recording(path, read_bytes);
    }
    Ok(recording)
}

/// The session id a Claude recording's filename carries.
fn session_stem(path: &Path) -> Result<String> {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("Claude recording has no file stem"))
}

/// Transcript filenames under the session's subagent directory, without metadata reads.
pub(super) fn visit_subagent_transcripts(
    path: &Path,
    mut visit: impl FnMut(String, PathBuf),
) -> Result<()> {
    let session = path
        .file_stem()
        .ok_or_else(|| anyhow!("Claude recording has no file stem"))?;
    let directory = path.with_file_name(session).join("subagents");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Subagent enumeration {} unavailable", directory.display())
            });
        }
    };
    for entry in entries {
        let entry = entry
            .with_context(|| format!("Subagent enumeration {} unavailable", directory.display()))?;
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            continue;
        }
        let Some(agent_id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.strip_prefix("agent-"))
        else {
            continue;
        };
        let agent_id = agent_id.to_owned();
        visit(agent_id, path);
    }
    Ok(())
}

pub(super) fn subagent_files(path: &Path) -> Result<Vec<SubagentFile>> {
    let session = session_stem(path)?;
    let mut files = Vec::new();
    visit_subagent_transcripts(path, |agent_id, path| {
        let meta = path.with_file_name(format!("agent-{agent_id}.meta.json"));
        let (recorded, metadata_note) = subagent_metadata(&meta);
        files.push(SubagentFile {
            carried_from: carried_from(&session, &path),
            metadata_note,
            agent_id,
            transcript: path,
            meta,
            tool_use_id: recorded["toolUseId"].as_str().map(str::to_owned),
            agent_type: recorded["agentType"].as_str().map(str::to_owned),
            model: recorded["model"].as_str().map(str::to_owned),
            plugin_steered: recorded["pluginSteered"] == true
                && recorded["requestNonInteractive"] != false,
            finished: recorded["finished"] == true,
        });
    })?;
    files.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
    Ok(files)
}

fn subagent_metadata(path: &Path) -> (Value, Option<String>) {
    const LIMIT: usize = 64 * 1024;
    let read = || -> Result<Value> {
        let file = crate::backend::open_regular_file(path)?;
        let mut bytes = Vec::new();
        file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            anyhow::bail!("metadata exceeds {LIMIT} bytes");
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    match read() {
        Ok(value) => (value, None),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            (Value::Null, None)
        }
        Err(error) => (
            Value::Null,
            Some(format!(
                "Subagent metadata {} unavailable: {error:#}",
                path.display()
            )),
        ),
    }
}

#[cfg(test)]
mod child_ending_cost_tests {
    use super::*;

    #[test]
    fn ending_reads_use_a_small_tail_and_expand_for_an_oversized_final_record() {
        let temporary = tempfile::TempDir::with_prefix("tapes-child-ending-cost-").unwrap();
        let root = temporary.path();
        let path = root.join("agent-fixture.jsonl");
        let opening =
            serde_json::json!({"type": "user", "sessionId": "parent", "agentId": "fixture"});
        let mut ending = serde_json::json!({"type": "assistant", "sessionId": "parent", "agentId": "fixture",
            "uuid": "ending", "timestamp": "2026-01-01T00:01:00Z", "message": {"stop_reason": "end_turn"}});
        let middle = serde_json::json!({"type": "user", "sessionId": "parent", "message": {"content": "x".repeat(128 * 1024)}});
        let housekeeping = serde_json::json!({"type": "cost-state"});
        fs::write(
            &path,
            format!("{opening}\n{middle}\n{ending}\n{housekeeping}\n"),
        )
        .unwrap();
        let read = child_ending_recording(&path, crate::backend::DEFAULT_READ_BYTES).unwrap();
        assert_eq!(read.tail.configured_bound, 64 * 1024);
        assert!(read.tail.truncated);
        assert!(child_ending(
            &path,
            &mut ChildIdentity::new("parent", &path),
            "fixture",
            false,
            crate::backend::DEFAULT_READ_BYTES
        )
        .unwrap()
        .is_some());
        ending["message"]["content"] = serde_json::json!("x".repeat(128 * 1024));
        fs::write(&path, format!("{opening}\n{ending}\n{housekeeping}\n")).unwrap();
        let read = child_ending_recording(&path, crate::backend::DEFAULT_READ_BYTES).unwrap();
        assert_eq!(
            read.tail.configured_bound,
            crate::backend::DEFAULT_READ_BYTES
        );
        assert!(child_ending(
            &path,
            &mut ChildIdentity::new("parent", &path),
            "fixture",
            false,
            crate::backend::DEFAULT_READ_BYTES
        )
        .unwrap()
        .is_some());
    }
}
