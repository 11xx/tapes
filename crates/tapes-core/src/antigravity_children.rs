//! Detached Antigravity children are named by a parent descriptor, a native
//! spawn step and the launch tool metadata in the child's own inbox.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use agent_tapes_discovery::NativeStore;
use anyhow::{ensure, Context, Result};
use serde_json::Value;

use crate::t3::query_sqlite;

const MAX_CHILDREN: usize = 64;
const MAX_SPAWN_BATCH_STEPS: u64 = MAX_CHILDREN as u64;
const MAX_BATCH_METADATA_BYTES: u64 = 64 * 1024;
const MAX_INBOX_ENTRIES: usize = 256;
const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const INVOKE_SUBAGENT_HEX: &str = "696E766F6B655F7375626167656E74";

pub(crate) struct DetachedChild {
    pub id: String,
    pub task: String,
    pub descriptor: PathBuf,
}

pub(crate) fn detached_children(store: &NativeStore, parent: &str) -> Result<Vec<DetachedChild>> {
    let identity = store
        .locate_exact(parent)?
        .context("missing Antigravity parent conversation database")?;
    let database = identity.locator().context("missing parent database path")?;
    let profile = database
        .parent()
        .and_then(Path::parent)
        .context("missing Antigravity profile")?;
    let brain = profile.join("brain");
    let system = brain.join(parent).join(".system_generated");
    let directory = system.join("subagents");
    for path in [&brain, &brain.join(parent), &system, &directory] {
        if !native_directory(path)? {
            return Ok(Vec::new());
        }
    }

    let mut children = Vec::new();
    let mut tasks = HashSet::new();
    let mut spawn_cache = HashMap::<u64, Option<SpawnAnchor>>::new();
    let mut json_bytes_left = MAX_JSON_BYTES;
    for (index, entry) in fs::read_dir(&directory)?.enumerate() {
        ensure!(
            index < MAX_CHILDREN,
            "Antigravity detached child directory exceeds {MAX_CHILDREN} entries"
        );
        let descriptor = entry?.path();
        let Some(child) = json_stem(&descriptor) else {
            continue;
        };
        let record = read_json(&descriptor, &mut json_bytes_left)?;
        ensure!(
            record["conversationId"].as_str() == Some(child) && child != parent,
            "Antigravity child descriptor has conflicting conversation identity"
        );
        let step = record["spawnStepIndex"]
            .as_u64()
            .context("Antigravity child descriptor has no spawn step")?;
        let native = store
            .locate_exact(child)?
            .context("missing Antigravity child conversation database")?;
        ensure!(
            native.locator().and_then(Path::parent) == database.parent(),
            "Antigravity child conversation database is in a different profile"
        );
        let task = inbox_task(&brain, parent, child, &mut json_bytes_left)?;
        ensure!(
            spawn_matches(database, step, &task, &mut spawn_cache)?,
            "Antigravity child launch does not match the parent database spawn step"
        );
        ensure!(
            tasks.insert(task.clone()),
            "multiple Antigravity children claim the same launch tool call"
        );
        children.push(DetachedChild {
            id: child.to_owned(),
            task,
            descriptor,
        });
    }
    children.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(children)
}

fn native_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        _ => anyhow::bail!("unreadable Antigravity native directory {}", path.display()),
    }
}

fn json_stem(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_suffix(".json")
}

fn read_json(path: &Path, bytes_left: &mut u64) -> Result<Value> {
    let bound = (*bytes_left).min(MAX_RECORD_BYTES);
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Antigravity native record is not a regular file"
    );
    let mut bytes = Vec::new();
    File::open(path)?.take(bound + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= bound,
        "Antigravity native record exceeds byte bound"
    );
    *bytes_left -= bytes.len() as u64;
    Ok(serde_json::from_slice(&bytes)?)
}

fn inbox_task(brain: &Path, parent: &str, child: &str, bytes_left: &mut u64) -> Result<String> {
    let child_root = brain.join(child);
    let system = child_root.join(".system_generated");
    let inbox = system.join("messages");
    for path in [&child_root, &system, &inbox] {
        ensure!(
            native_directory(path)?,
            "missing Antigravity child launch inbox"
        );
    }
    let mut task = None;
    for (index, entry) in fs::read_dir(&inbox)?.enumerate() {
        ensure!(
            index < MAX_INBOX_ENTRIES,
            "Antigravity child inbox exceeds {MAX_INBOX_ENTRIES} entries"
        );
        let path = entry?.path();
        if matches!(json_stem(&path), None | Some("read")) {
            continue;
        }
        let message = read_json(&path, bytes_left)?;
        let tool = &message["sourceMetadata"]["tool"];
        let call = &tool["toolCall"];
        if message["sender"].as_str() != Some(parent)
            || call["name"].as_str() != Some("invoke_subagent")
        {
            continue;
        }
        ensure!(
            tool["conversationId"].as_str() == Some(parent),
            "Antigravity child launch has a conflicting parent conversation"
        );
        let id = call["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Antigravity child launch has no tool call ID")?;
        ensure!(
            task.replace(id.to_owned()).is_none(),
            "Antigravity child has multiple launch messages"
        );
    }
    task.context("Antigravity child's inbox does not record the parent's launch tool call")
}

struct SpawnAnchor {
    /// Tool call ID on `idx == step` itself, when that step is `invoke_subagent`.
    anchor_task: Option<String>,
    /// Earliest contiguous `step_type = 132, step_format = 0` step in the turn
    /// ending at `step`, computed lazily when a sibling in a parallel launch
    /// batch does not match `idx == step` directly.
    batch_start: Option<u64>,
}

fn spawn_matches(
    database: &Path,
    step: u64,
    task: &str,
    cache: &mut HashMap<u64, Option<SpawnAnchor>>,
) -> Result<bool> {
    let Some(anchor) = (match cache.entry(step) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut().as_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(load_spawn_anchor(database, step)?).as_mut()
        }
    }) else {
        return Ok(false);
    };
    if anchor.anchor_task.as_deref() == Some(task) {
        return Ok(true);
    }
    // Parallel `invoke_subagent` calls in one turn share the batch's trailing
    // `spawnStepIndex`. Walk backwards only through contiguous `step_type = 132`
    // tool steps in the same turn, bounded by `MAX_SPAWN_BATCH_STEPS`.
    let batch_start = match anchor.batch_start {
        Some(start) => start,
        None => {
            let start = contiguous_tool_batch_start(database, step)?;
            anchor.batch_start = Some(start);
            start
        }
    };
    if batch_start >= step || task.len() > MAX_RECORD_BYTES as usize {
        return Ok(false);
    }
    let task_hex = hex_upper(task.as_bytes());
    let bound = MAX_RECORD_BYTES * 4 + 512;
    let rows = query_sqlite(
        database,
        &format!(
            "SELECT hex(step_payload) AS payload FROM steps
         WHERE idx >= {batch_start} AND idx < {step}
           AND step_type = 132 AND step_format = 0
           AND typeof(step_payload) = 'blob' AND length(step_payload) <= {MAX_RECORD_BYTES}
           AND instr(step_payload, X'{INVOKE_SUBAGENT_HEX}') > 0
           AND instr(step_payload, X'{task_hex}') > 0
         LIMIT 2"
        ),
        bound,
    )?;
    let mut matches = 0usize;
    for row in &rows {
        if row["payload"]
            .as_str()
            .and_then(decode_hex)
            .is_some_and(|blob| is_invoke_subagent_task(&blob, task))
        {
            matches += 1;
        }
    }
    Ok(matches == 1)
}

fn load_spawn_anchor(database: &Path, step: u64) -> Result<Option<SpawnAnchor>> {
    // Detached invoke step, using TrajectoryStep.metadata.tool_call.
    let bound = MAX_RECORD_BYTES * 2 + 256;
    let rows = query_sqlite(
        database,
        &format!(
            "SELECT hex(step_payload) AS payload FROM steps
         WHERE idx = {step} AND step_type = 132 AND step_format = 0
           AND typeof(step_payload) = 'blob' AND length(step_payload) <= {MAX_RECORD_BYTES}
         LIMIT 2"
        ),
        bound,
    )?;
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let Some(bytes) = row["payload"].as_str().and_then(decode_hex) else {
        return Ok(None);
    };
    let Some((id, name)) = extract_tool_call(&bytes) else {
        return Ok(None);
    };
    if id.is_empty() || name.is_empty() {
        return Ok(None);
    }
    let anchor_task = (name == b"invoke_subagent")
        .then(|| std::str::from_utf8(id).ok().map(str::to_owned))
        .flatten();
    Ok(Some(SpawnAnchor {
        anchor_task,
        batch_start: None,
    }))
}

fn contiguous_tool_batch_start(database: &Path, step: u64) -> Result<u64> {
    let lo = step.saturating_sub(MAX_SPAWN_BATCH_STEPS - 1);
    let rows = query_sqlite(
        database,
        &format!(
            "SELECT idx, step_type, step_format, typeof(step_payload) AS kind
         FROM steps
         WHERE idx <= {step} AND idx >= {lo}
         ORDER BY idx DESC
         LIMIT {MAX_SPAWN_BATCH_STEPS}"
        ),
        MAX_BATCH_METADATA_BYTES,
    )?;
    let mut start = step;
    let mut expected = Some(step);
    for row in &rows {
        let Some(want) = expected else {
            break;
        };
        if row["idx"].as_u64() != Some(want)
            || row["step_type"].as_u64() != Some(132)
            || row["step_format"].as_u64() != Some(0)
            || row["kind"].as_str() != Some("blob")
        {
            break;
        }
        start = want;
        expected = want.checked_sub(1);
    }
    Ok(start)
}

fn extract_tool_call(step: &[u8]) -> Option<(&[u8], &[u8])> {
    let call = length_field(step, 5).and_then(|metadata| length_field(metadata, 4))?;
    Some((length_field(call, 1)?, length_field(call, 2)?))
}

fn is_invoke_subagent_task(step: &[u8], task: &str) -> bool {
    extract_tool_call(step)
        .is_some_and(|(id, name)| id == task.as_bytes() && name == b"invoke_subagent")
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| {
            hex.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect()
}

fn hex_upper(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Read one singular protobuf bytes field, rejecting malformed or repeated fields.
pub(crate) fn length_field(mut input: &[u8], wanted: u64) -> Option<&[u8]> {
    let mut result = None;
    while !input.is_empty() {
        let tag = varint(&mut input)?;
        let field = tag >> 3;
        if field == 0 {
            return None;
        }
        let length = match tag & 7 {
            0 if field != wanted => {
                varint(&mut input)?;
                continue;
            }
            1 if field != wanted => 8,
            2 => usize::try_from(varint(&mut input)?).ok()?,
            5 if field != wanted => 4,
            _ => return None,
        };
        let (value, rest) = input.split_at_checked(length)?;
        if field == wanted && result.replace(value).is_some() {
            return None;
        }
        input = rest;
    }
    result
}

fn varint(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = input.split_first()?;
        *input = rest;
        if shift == 63 && *byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}
