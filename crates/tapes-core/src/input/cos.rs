//! Read-only, bounded import of Chat on Steroids' observed ChatGPT messages.
//!
//! COS persists sessions in `sessions/<cos-id>/meta.json` and
//! `sessions/<cos-id>/messages/<opaque>.json`. These files are *observations*;
//! opening an old chat does not prove every historical message was captured.
//! Never claim an account export or a complete native conversation graph.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::content::{
    self, ArtifactCitation, ArtifactCitationSource, ArtifactReference, ContentAvailability,
    ContentCarrier, ContentCoverage, ContentPart, MAX_ARTIFACT_REFERENCES,
};
use crate::model::{
    BoundedText, ByteSpan, ReadEvidence, ReadRange, ReadRangeKind, RecordRef, Role, ScopeAuthority,
    Session, SourceDescriptor, SourceLocation, SourceScope, Turn, TurnKind,
};

use super::budget::Budget;
use super::dil;
use super::{
    encode_component, metadata_revision, observation_revision, sha256_hex, InputDataset,
    InputOccurrence, InputOptions, MAX_ARTIFACT_BODY_CHARS, MAX_MEMBERS,
};

const OBSERVATION_GAP: &str = "cos-observation-only: history not observed by COS is unknown";
const MAX_RENDERED_HTML_SCAN_BYTES: usize = 512 * 1024;
const MAX_RENDERED_SVG_BYTES: usize = 256 * 1024;
const MAX_RENDERED_VISUALS_PER_MESSAGE: usize = 16;
const MAX_RENDERED_IMAGES_PER_MESSAGE: usize = 16;
const MAX_HTML_SCAN_ITERATIONS: usize = 4_096;
const MAX_EXTRACTED_PARTS: usize = 64;

struct FileObservation {
    value: Value,
    len: u64,
    digest: String,
    revision: String,
}

enum CosFileError {
    /// Admission violation (symlink, FIFO, non-regular file). Never swallowed.
    Refused(anyhow::Error),
    /// Aggregate scan or decoded byte budget exhausted; stop scanning cleanly.
    BudgetExhausted(anyhow::Error),
    /// Aggregate member count bound reached; stop scanning cleanly.
    MemberLimit(anyhow::Error),
    /// Single file exceeds `--record-bytes`.
    RecordBytesBound { len: u64, message: String },
    /// Aggregate `--resident-bytes` exhausted for this file.
    ResidentBytesBound { len: u64, message: String },
    /// Unreadable file, size changed mid-read, or malformed JSON.
    Unreadable { len: u64, message: String },
}

struct CosMessageRecord {
    seq: Option<u64>,
    member: String,
    kind: &'static str,
    message_id: Option<String>,
    parent_id: Option<String>,
    content_seq: Option<u64>,
    origin: Option<u64>,
    authored_at: Option<i64>,
    turn: Turn,
    span: ByteSpan,
    digest: String,
    artifacts: Vec<ArtifactReference>,
}

/// Reorder observed COS messages along an unambiguous linear ChatGPT `parentId`
/// chain when the observed records form one without contradictions. Otherwise
/// keep COS observation `seq` order and explain why.
fn order_cos_messages(
    mut records: Vec<CosMessageRecord>,
) -> (Vec<CosMessageRecord>, &'static str, String) {
    records.sort_by(|a, b| {
        a.seq
            .unwrap_or(u64::MAX)
            .cmp(&b.seq.unwrap_or(u64::MAX))
            .then_with(|| a.member.cmp(&b.member))
    });
    let text_positions: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.kind == "user_message" || record.kind == "assistant_message")
        .map(|(index, _)| index)
        .collect();
    if text_positions.len() <= 1 {
        return (
            records,
            "order=observation-seq",
            "Turns are in COS observation sequence order.".to_owned(),
        );
    }
    match reconstruct_parent_chain(&records, &text_positions) {
        Ok(chain) => {
            let mut leading_images = Vec::new();
            let mut trailing_images: HashMap<usize, Vec<usize>> = HashMap::new();
            let mut last_text: Option<usize> = None;
            for (index, record) in records.iter().enumerate() {
                if record.kind == "user_message" || record.kind == "assistant_message" {
                    last_text = Some(index);
                } else if let Some(prev) = last_text {
                    trailing_images.entry(prev).or_default().push(index);
                } else {
                    leading_images.push(index);
                }
            }
            let mut slots: Vec<Option<CosMessageRecord>> = records.into_iter().map(Some).collect();
            let mut ordered = Vec::with_capacity(slots.len());
            for index in leading_images {
                if let Some(record) = slots[index].take() {
                    ordered.push(record);
                }
            }
            for index in chain {
                if let Some(record) = slots[index].take() {
                    ordered.push(record);
                }
                if let Some(images) = trailing_images.remove(&index) {
                    for image_index in images {
                        if let Some(record) = slots[image_index].take() {
                            ordered.push(record);
                        }
                    }
                }
            }
            (
                ordered,
                "order=parent-chain",
                "Turns are ordered by ChatGPT parentId links; unobserved messages or branches may still be absent.".to_owned(),
            )
        }
        Err(reason) => (
            records,
            "order=observation-seq",
            format!(
                "Turns are in COS observation sequence order (parentId chain not used: {reason}); \
                 this need not equal the original ChatGPT message order."
            ),
        ),
    }
}

fn reconstruct_parent_chain(
    records: &[CosMessageRecord],
    text_positions: &[usize],
) -> std::result::Result<Vec<usize>, String> {
    let mut assistants: HashMap<&str, usize> = HashMap::new();
    for &index in text_positions {
        let record = &records[index];
        if record.kind == "assistant_message" {
            let Some(message_id) = record.message_id.as_deref() else {
                return Err("assistant message lacks messageId".to_owned());
            };
            if assistants.insert(message_id, index).is_some() {
                return Err("duplicate assistant messageId".to_owned());
            }
        }
    }
    let mut roots = Vec::new();
    let mut children_by_assistant: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut unobserved_parents = 0usize;
    for &index in text_positions {
        let record = &records[index];
        if record.kind != "user_message" {
            continue;
        }
        match record.parent_id.as_deref() {
            None | Some("") | Some("root") => roots.push(index),
            Some(parent_id) if assistants.contains_key(parent_id) => {
                children_by_assistant
                    .entry(parent_id)
                    .or_default()
                    .push(index);
            }
            Some(_) => unobserved_parents += 1,
        }
    }
    if unobserved_parents > 0 {
        let noun = if unobserved_parents == 1 {
            "prompt names"
        } else {
            "prompts name"
        };
        return Err(format!("{unobserved_parents} {noun} an unobserved parent"));
    }
    if roots.is_empty() {
        return Err("no root prompt in observed messages".to_owned());
    }
    if roots.len() > 1 {
        return Err(format!(
            "{} root prompts observed (edited or branched)",
            roots.len()
        ));
    }
    if children_by_assistant
        .values()
        .any(|children| children.len() > 1)
    {
        return Err("multiple prompts reply to one assistant message (branched)".to_owned());
    }
    let mut unreferenced = Vec::new();
    let mut pairs = Vec::new();
    for &index in text_positions {
        let record = &records[index];
        if record.kind != "assistant_message" {
            continue;
        }
        let message_id = record
            .message_id
            .as_deref()
            .expect("assistant messageId was validated");
        if let Some(children) = children_by_assistant.get(message_id) {
            pairs.push((index, children[0]));
        } else {
            unreferenced.push(index);
        }
    }
    if unreferenced.len() > 1 {
        return Err(format!(
            "{} unreferenced assistant answers (interim or unlinked)",
            unreferenced.len()
        ));
    }
    if pairs.len() >= 2 {
        let mut seen_cseq = HashSet::new();
        for &(assistant_idx, _) in &pairs {
            let Some(cseq) = records[assistant_idx].content_seq else {
                return Err("missing contentSeq on linked answers".to_owned());
            };
            if !seen_cseq.insert(cseq) {
                return Err("duplicate contentSeq on linked answers".to_owned());
            }
        }
        pairs.sort_by_key(|&(assistant_idx, _)| {
            records[assistant_idx]
                .content_seq
                .expect("content_seq validated")
        });
        let by_cseq: Vec<usize> = pairs.iter().map(|&(a, _)| a).collect();
        let origins: Option<Vec<u64>> = pairs.iter().map(|&(a, _)| records[a].origin).collect();
        if let Some(origins) = origins {
            if origins.iter().copied().collect::<HashSet<_>>().len() == origins.len() {
                let mut by_origin = pairs.clone();
                by_origin.sort_by_key(|&(a, _)| records[a].origin.expect("origin present"));
                if by_origin.iter().map(|&(a, _)| a).collect::<Vec<_>>() != by_cseq {
                    return Err("assistant contentSeq disagrees with origin".to_owned());
                }
            }
        }
        let seqs: Option<Vec<u64>> = pairs.iter().map(|&(a, _)| records[a].seq).collect();
        if let Some(seqs) = seqs {
            if seqs.iter().copied().collect::<HashSet<_>>().len() == seqs.len() {
                let mut by_seq = pairs.clone();
                by_seq.sort_by_key(|&(a, _)| records[a].seq.expect("seq present"));
                if by_seq.iter().map(|&(a, _)| a).collect::<Vec<_>>() != by_cseq {
                    return Err("assistant contentSeq disagrees with observation seq".to_owned());
                }
            }
        }
    }
    let mut chain = Vec::with_capacity(text_positions.len());
    chain.push(roots[0]);
    for (assistant_idx, user_idx) in pairs {
        chain.push(assistant_idx);
        chain.push(user_idx);
    }
    if let Some(&last_assistant) = unreferenced.first() {
        chain.push(last_assistant);
    }
    if chain.len() != text_positions.len() {
        return Err("observed messages do not form a single chain".to_owned());
    }
    let mut last_authored: Option<i64> = None;
    for &index in &chain {
        if let Some(authored) = records[index].authored_at {
            if last_authored.is_some_and(|prev| authored < prev) {
                return Err("authoredAt timestamps contradict parentId chain".to_owned());
            }
            last_authored = Some(authored);
        }
    }
    Ok(chain)
}

/// COS uses Unix milliseconds for both observed and authored timestamps.
fn cos_time(value: &Value) -> Option<DateTime<Utc>> {
    value.as_i64().and_then(DateTime::from_timestamp_millis)
}

fn gap(span: ByteSpan, reason: impl Into<String>, gaps: &mut Vec<crate::model::ReadGap>) {
    gaps.push(crate::model::ReadGap {
        span,
        reason: reason.into(),
    });
}

fn open_regular_no_follow(path: &Path) -> std::result::Result<File, CosFileError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| match error.raw_os_error() {
                Some(libc::ELOOP) => {
                    CosFileError::Refused(anyhow!("COS record is a symlink: {}", path.display()))
                }
                Some(libc::EISDIR) => CosFileError::Refused(anyhow!(
                    "COS record is not a regular file: {}",
                    path.display()
                )),
                _ => CosFileError::Unreadable {
                    len: 0,
                    message: format!("open COS record {}: {error}", path.display()),
                },
            })?;
        let metadata = file.metadata().map_err(|error| CosFileError::Unreadable {
            len: 0,
            message: format!("stat COS record {}: {error}", path.display()),
        })?;
        if !metadata.is_file() {
            return Err(CosFileError::Refused(anyhow!(
                "COS record is not a regular file: {}",
                path.display()
            )));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path).map_err(|error| CosFileError::Unreadable {
            len: 0,
            message: format!("stat COS record {}: {error}", path.display()),
        })?;
        if meta.file_type().is_symlink() {
            return Err(CosFileError::Refused(anyhow!(
                "COS record is a symlink: {}",
                path.display()
            )));
        }
        if !meta.file_type().is_file() {
            return Err(CosFileError::Refused(anyhow!(
                "COS record is not a regular file: {}",
                path.display()
            )));
        }
        crate::backend::open_regular_file(path).map_err(|error| CosFileError::Unreadable {
            len: meta.len(),
            message: format!("open COS record {}: {error}", path.display()),
        })
    }
}

fn cos_file(
    path: &Path,
    budget: &Budget,
    options: &InputOptions,
    observations: &mut Vec<String>,
) -> std::result::Result<FileObservation, CosFileError> {
    let file = open_regular_no_follow(path)?;
    let metadata = file.metadata().map_err(|error| CosFileError::Unreadable {
        len: 0,
        message: format!("stat COS record {}: {error}", path.display()),
    })?;
    let len = metadata.len();
    if len > options.record_bytes {
        return Err(CosFileError::RecordBytesBound {
            len,
            message: format!("COS record {} exceeds record-byte bound", path.display()),
        });
    }
    if let Err(error) = budget.add_members(1) {
        return Err(CosFileError::MemberLimit(error));
    }
    if !budget.reserve_resident(len) {
        return Err(CosFileError::ResidentBytesBound {
            len,
            message: format!("COS record {} exceeds resident-byte bound", path.display()),
        });
    }
    if let Err(error) = budget.charge_scan(len) {
        return Err(CosFileError::BudgetExhausted(error.into()));
    }
    if let Err(error) = budget.charge_decoded(len) {
        return Err(CosFileError::BudgetExhausted(error.into()));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    let mut reader = file.take(len.saturating_add(1));
    reader
        .read_to_end(&mut bytes)
        .map_err(|error| CosFileError::Unreadable {
            len,
            message: format!("read COS record {}: {error}", path.display()),
        })?;
    if bytes.len() as u64 != len {
        return Err(CosFileError::Unreadable {
            len: bytes.len() as u64,
            message: format!("COS record {} changed while reading", path.display()),
        });
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|error| CosFileError::Unreadable {
            len,
            message: format!("decode COS record {}: {error}", path.display()),
        })?;
    if !value.is_object() {
        return Err(CosFileError::Unreadable {
            len,
            message: format!("COS record {} is not a JSON object", path.display()),
        });
    }
    let digest = sha256_hex(&bytes);
    let revision = metadata_revision(&metadata);
    observations.push(format!("{}:{len}:{revision}:{digest}", path.display()));
    Ok(FileObservation {
        value,
        len,
        digest,
        revision,
    })
}

fn entry_exists_no_follow(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("stat {}", path.display())),
    }
}

fn session_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!("COS input path does not exist: {}", root.display());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("stat COS input {}", root.display()));
        }
    };
    let kind = metadata.file_type();
    if kind.is_symlink() {
        bail!("COS input path is a symlink: {}", root.display());
    }
    if !kind.is_dir() {
        bail!("COS input must be a real directory: {}", root.display());
    }
    if entry_exists_no_follow(&root.join("meta.json"))?
        || entry_exists_no_follow(&root.join("events.jsonl"))?
    {
        return Ok(vec![root.to_path_buf()]);
    }
    let mut paths = Vec::new();
    for item in fs::read_dir(root)? {
        let item = item?;
        let kind = item.file_type()?;
        if kind.is_symlink() {
            bail!("COS input contains a symlink: {}", item.path().display());
        }
        if kind.is_dir() {
            if paths.len() >= MAX_MEMBERS {
                bail!("COS input exceeds the member count bound");
            }
            paths.push(item.path());
        }
    }
    paths.sort();
    Ok(paths)
}

#[allow(clippy::too_many_arguments)]
fn session_record(
    path: &Path,
    root: &Path,
    options: &InputOptions,
    budget: &Budget,
    observations: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
    identity_complete: &mut bool,
    scan_truncated: &mut bool,
    budget_stopped: &mut bool,
    collection_gaps: &mut usize,
) -> Result<Option<InputOccurrence>> {
    let observation_start = observations.len();
    let meta = match cos_file(&path.join("meta.json"), budget, options, observations) {
        Ok(meta) => meta,
        Err(CosFileError::Refused(error)) => return Err(error),
        Err(CosFileError::BudgetExhausted(error)) | Err(CosFileError::MemberLimit(error)) => {
            *identity_complete = false;
            *scan_truncated = true;
            *budget_stopped = true;
            *collection_gaps += 1;
            diagnostics.push(format!("{}: {error:#}", path.display()));
            return Ok(None);
        }
        Err(
            CosFileError::RecordBytesBound { message, .. }
            | CosFileError::ResidentBytesBound { message, .. }
            | CosFileError::Unreadable { message, .. },
        ) => {
            *identity_complete = false;
            *collection_gaps += 1;
            diagnostics.push(format!(
                "{}: unreadable COS metadata: {message}",
                path.display()
            ));
            return Ok(None);
        }
    };
    let id = match meta.value.get("conversationId") {
        None | Some(Value::Null) => {
            let chat_ids_populated = match meta.value.get("chatIds") {
                None | Some(Value::Null) => false,
                Some(Value::Array(items)) => !items.is_empty(),
                Some(_) => true,
            };
            if chat_ids_populated {
                *identity_complete = false;
                *collection_gaps += 1;
                diagnostics.push(format!(
                    "{}: missing COS conversationId with populated chatIds",
                    path.display()
                ));
            } else {
                // Metadata was read completely: this COS session has no native chat ID,
                // so it cannot hide an ID the caller may be looking for.
                diagnostics.push(format!("{}: missing COS conversationId", path.display()));
            }
            return Ok(None);
        }
        Some(Value::String(id)) if id.is_empty() => {
            let chat_ids_populated = match meta.value.get("chatIds") {
                None | Some(Value::Null) => false,
                Some(Value::Array(items)) => !items.is_empty(),
                Some(_) => true,
            };
            if chat_ids_populated {
                *identity_complete = false;
                *collection_gaps += 1;
                diagnostics.push(format!(
                    "{}: empty COS conversationId with populated chatIds",
                    path.display()
                ));
            } else {
                diagnostics.push(format!("{}: missing COS conversationId", path.display()));
            }
            return Ok(None);
        }
        Some(Value::String(id)) if id.len() <= 128 => id.clone(),
        Some(_) => {
            *identity_complete = false;
            *collection_gaps += 1;
            diagnostics.push(format!("{}: malformed COS conversationId", path.display()));
            return Ok(None);
        }
    };
    match meta.value.get("chatIds") {
        None | Some(Value::Null) => {}
        Some(Value::Array(chat_ids)) => {
            if chat_ids
                .iter()
                .any(|chat_id| chat_id.as_str() != Some(id.as_str()))
            {
                *identity_complete = false;
                *collection_gaps += 1;
                diagnostics.push(format!(
                    "{}: COS metadata has conflicting chatIds",
                    path.display()
                ));
                return Ok(None);
            }
        }
        Some(_) => {
            *identity_complete = false;
            *collection_gaps += 1;
            diagnostics.push(format!(
                "{}: COS metadata has non-array chatIds",
                path.display()
            ));
            return Ok(None);
        }
    }
    let mut notes = vec![
        "COS records only observed ChatGPT messages; history, tool activity, revisions, and attachments may be absent. This is not a complete account export.".to_owned(),
        "COS session start/update timestamps describe COS's recording, not the original ChatGPT conversation.".to_owned(),
    ];
    let mut gaps = vec![crate::model::ReadGap {
        span: ByteSpan { start: 0, end: 0 },
        reason: OBSERVATION_GAP.to_owned(),
    }];
    let mut offset = meta.len;
    let mut turns = Vec::new();
    let mut read_spans = Vec::new();
    let mut read_hashes = Vec::new();
    let mut message_records = Vec::new();
    let dir = path.join("messages");
    match fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            notes.push("COS messages directory is absent".to_owned());
            gap(
                ByteSpan {
                    start: offset,
                    end: offset,
                },
                "cos-messages-directory-missing",
                &mut gaps,
            );
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat COS messages directory {}", dir.display()));
        }
        Ok(dir_meta) => {
            if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
                bail!("COS messages path is not a directory: {}", dir.display());
            }
            let mut files = Vec::new();
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() || !kind.is_file() {
                    bail!(
                        "COS messages has non-regular member: {}",
                        entry.path().display()
                    );
                }
                if entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    files.push(entry.path());
                    if files.len() > MAX_MEMBERS {
                        bail!("COS messages exceed member count bound");
                    }
                }
            }
            files.sort();
            for file in files {
                let member = file.strip_prefix(path)?.to_string_lossy().to_string();
                let record = match cos_file(&file, budget, options, observations) {
                    Ok(record) => record,
                    Err(CosFileError::Refused(error)) => return Err(error),
                    Err(CosFileError::BudgetExhausted(error)) => {
                        *identity_complete = false;
                        *scan_truncated = true;
                        *budget_stopped = true;
                        *collection_gaps += 1;
                        diagnostics.push(format!("{}: {error:#}", file.display()));
                        gap(
                            ByteSpan {
                                start: offset,
                                end: offset,
                            },
                            format!("{member}: input-budget"),
                            &mut gaps,
                        );
                        break;
                    }
                    Err(CosFileError::MemberLimit(error)) => {
                        *identity_complete = false;
                        *scan_truncated = true;
                        *budget_stopped = true;
                        *collection_gaps += 1;
                        diagnostics.push(format!("{}: {error:#}", file.display()));
                        gap(
                            ByteSpan {
                                start: offset,
                                end: offset,
                            },
                            format!("{member}: member-count-bound"),
                            &mut gaps,
                        );
                        break;
                    }
                    Err(CosFileError::RecordBytesBound { len, message }) => {
                        let span = ByteSpan {
                            start: offset,
                            end: offset.saturating_add(len),
                        };
                        offset = span.end;
                        diagnostics.push(format!("{}: {message}", file.display()));
                        gap(span, format!("{member}: record-bytes-bound"), &mut gaps);
                        continue;
                    }
                    Err(CosFileError::ResidentBytesBound { len, message }) => {
                        let span = ByteSpan {
                            start: offset,
                            end: offset.saturating_add(len),
                        };
                        offset = span.end;
                        diagnostics.push(format!("{}: {message}", file.display()));
                        gap(span, format!("{member}: resident-byte-bound"), &mut gaps);
                        continue;
                    }
                    Err(CosFileError::Unreadable { len, message }) => {
                        let span = ByteSpan {
                            start: offset,
                            end: offset.saturating_add(len),
                        };
                        offset = span.end;
                        diagnostics.push(format!("{}: {message}", file.display()));
                        gap(
                            span,
                            format!("{member}: unreadable-or-malformed"),
                            &mut gaps,
                        );
                        continue;
                    }
                };
                let span = ByteSpan {
                    start: offset,
                    end: offset.saturating_add(record.len),
                };
                offset = span.end;
                let record_kind: &'static str = match record.value["kind"].as_str() {
                    Some("user_message") => "user_message",
                    Some("assistant_message") => "assistant_message",
                    Some("native_image") => "native_image",
                    Some("tool_call") => continue, // COS tool-call metadata is not provider-authored conversation text.
                    _ => {
                        gap(span, format!("{member}: unrecognized-kind"), &mut gaps);
                        continue;
                    }
                };
                if record.value["retracted"].as_bool() == Some(true) {
                    continue;
                }
                if record.value["conversationId"]
                    .as_str()
                    .is_some_and(|other| other != id)
                {
                    gap(
                        span,
                        format!("{member}: conflicting-conversation-id"),
                        &mut gaps,
                    );
                    continue;
                }
                if record_kind == "native_image" {
                    let (turn, msg_artifacts) =
                        normalize_native_image(&record.value, path, &member, span, record.revision);
                    message_records.push(CosMessageRecord {
                        seq: record.value["seq"].as_u64(),
                        member,
                        kind: record_kind,
                        message_id: record.value["messageId"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned),
                        parent_id: None,
                        content_seq: record.value["contentSeq"].as_u64(),
                        origin: record.value["origin"].as_u64(),
                        authored_at: record.value["authoredAt"].as_i64(),
                        turn,
                        span,
                        digest: record.digest,
                        artifacts: msg_artifacts,
                    });
                    continue;
                }
                let Some(message_id) = record.value["messageId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                else {
                    gap(span, format!("{member}: missing-message-id"), &mut gaps);
                    continue;
                };
                let Some(text) = record.value["message"]["text"].as_str() else {
                    gap(span, format!("{member}: missing-message-text"), &mut gaps);
                    continue;
                };
                if record.value["renderedHtml"]["truncated"].as_bool() == Some(true) {
                    gap(
                        span,
                        format!("{member}: rendered-html-truncated"),
                        &mut gaps,
                    );
                }
                let kind = if record_kind == "user_message" {
                    TurnKind::Operator
                } else {
                    TurnKind::Assistant
                };
                let role = if kind == TurnKind::Operator {
                    Role::User
                } else {
                    Role::Assistant
                };
                let ts = cos_time(&record.value["authoredAt"])
                    .or_else(|| cos_time(&record.value["time"]));
                let pointer = format!("/{member}");
                let reference = RecordRef {
                    domain: format!("cos-session:{}", path.display()),
                    revision: Some(record.revision),
                    span: Some(span),
                    native_id: Some(message_id.to_owned()),
                    part_index: 0,
                    content_part_index: None,
                    pointer: Some(pointer.clone()),
                };
                let projected =
                    project_cos_message(text, &record.value, record_kind, &pointer, &reference);
                let truncated = record.value["message"]["truncated"].as_bool() == Some(true);
                let chars = record.value["message"]["chars"]
                    .as_u64()
                    .and_then(|c| usize::try_from(c).ok());
                message_records.push(CosMessageRecord {
                    seq: record.value["seq"].as_u64(),
                    member,
                    kind: record_kind,
                    message_id: Some(message_id.to_owned()),
                    parent_id: record.value["parentId"]
                        .as_str()
                        .filter(|parent| !parent.is_empty())
                        .map(str::to_owned),
                    content_seq: record.value["contentSeq"].as_u64(),
                    origin: record.value["origin"].as_u64(),
                    authored_at: record.value["authoredAt"].as_i64(),
                    turn: Turn {
                        origin: None,
                        text_truncated: truncated.then_some(true),
                        text_chars: if truncated { chars } else { None },
                        context_event: None,
                        model: None,
                        role,
                        kind,
                        text: projected.text,
                        ts,
                        ordinal: 0,
                        native_id: Some(message_id.to_owned()),
                        request_turn_id: record.value["turnId"].as_str().map(str::to_owned),
                        metadata: None,
                        record_ref: Some(reference),
                        channel: None,
                        recipient: None,
                        parts: projected.parts,
                        coverage: projected.coverage,
                        tool: None,
                    },
                    span,
                    digest: record.digest,
                    artifacts: projected.artifacts,
                });
            }
        }
    }
    let (message_records, order_option, order_note) = order_cos_messages(message_records);
    notes.push(order_note);
    let mut session_artifacts = Vec::new();
    for record in message_records {
        let mut turn = record.turn;
        turn.ordinal = turns.len();
        turns.push(turn);
        read_spans.push(record.span);
        read_hashes.push(record.digest);
        for artifact in record.artifacts {
            if session_artifacts.len() >= MAX_ARTIFACT_REFERENCES {
                break;
            }
            session_artifacts.push(artifact);
        }
    }
    if !turns
        .iter()
        .any(|turn| matches!(turn.kind, TurnKind::Operator | TurnKind::Assistant))
    {
        notes.push("COS has no captured user/assistant messages in this session".to_owned());
    }
    let scope = options.source_scope.clone().map(|value| SourceScope {
        value,
        authority: ScopeAuthority::Declared,
    });
    let mut source = SourceDescriptor::supplied(
        "cos",
        "cos-session-directory",
        Some("chat-on-steroids"),
        path.display().to_string(),
        scope,
    );
    source.service = Some("chatgpt".to_owned());
    source.route = Some("cos".to_owned());
    source.producer_authority = Some(ScopeAuthority::Declared);
    source.location = Some(SourceLocation {
        locator: path.display().to_string(),
        native_path: None,
        member: path
            .file_name()
            .map(|name| name.to_string_lossy().to_string()),
        container: Some(root.display().to_string()),
    });
    let session = Session {
        id,
        occurrence: None,
        source,
        metadata: None,
        model: None,
        model_observation: None,
        model_selections: Vec::new(),
        launch: None,
        title: meta.value["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .map(str::to_owned),
        derived_title: None,
        derived_title_truncated: None,
        directory: None,
        started_at: cos_time(&meta.value["startedAt"]),
        last_activity_at: cos_time(&meta.value["updatedAt"])
            .or_else(|| cos_time(&meta.value["endedAt"])),
        live: None,
        cost: None,
        tokens: None,
        accounting: None,
        start_uncertain: false,
        usage_detail: None,
        list_price_estimate: None,
        t3: None,
    };
    let evidence = ReadEvidence {
        source_length: offset,
        configured_bound: options.record_bytes,
        coordinate_domain: "cos-session-virtual-file-bytes".to_owned(),
        source_revision: Some(observation_revision(&observations[observation_start..])),
        source_prefix_digest: None,
        source_prefix_sha256: None,
        producer: Some("chat-on-steroids".to_owned()),
        projection: crate::model::SESSION_SCHEMA.to_owned(),
        projection_options: vec![
            "format=cos".to_owned(),
            "coverage=observed".to_owned(),
            order_option.to_owned(),
        ],
        observed_at: Utc::now(),
        ranges: vec![ReadRange {
            kind: ReadRangeKind::Tail,
            span: ByteSpan {
                start: 0,
                end: offset,
            },
        }],
        records: read_spans,
        context_records: vec![ByteSpan {
            start: 0,
            end: meta.len,
        }],
        gaps,
        unmapped: None,
        record_sha256: read_hashes,
        reader: Some(crate::reader::identity()),
    };
    Ok(Some(InputOccurrence {
        session,
        turns,
        artifacts: session_artifacts,
        graph: None,
        evidence,
        terminal: None,
        trailing_record: None,
        notes,
        format: "cos".to_owned(),
        member: path.display().to_string(),
        ordinal: 0,
        collection_gaps: 0,
    }))
}

pub(super) fn load(options: &InputOptions) -> Result<InputDataset> {
    let budget = Budget::new(options);
    let mut occurrences = Vec::new();
    let mut diagnostics = Vec::new();
    let mut observation_parts = Vec::new();
    let mut identity_complete = true;
    let mut scan_truncated = false;
    let mut budget_stopped = false;
    let mut collection_gaps = 0;
    let mut scanned = 0;
    'roots: for root in &options.paths {
        for path in session_paths(root)? {
            if budget_stopped || budget.exhausted() {
                identity_complete = false;
                scan_truncated = true;
                break 'roots;
            }
            scanned += 1;
            if let Some(occurrence) = session_record(
                &path,
                root,
                options,
                &budget,
                &mut observation_parts,
                &mut diagnostics,
                &mut identity_complete,
                &mut scan_truncated,
                &mut budget_stopped,
                &mut collection_gaps,
            )? {
                occurrences.push(occurrence);
            }
            if budget_stopped || budget.exhausted() {
                identity_complete = false;
                scan_truncated = true;
                break 'roots;
            }
        }
    }
    if occurrences.is_empty() {
        if scan_truncated || !identity_complete {
            bail!(
                "COS input discovery is incomplete and produced no readable conversation sessions; {}",
                diagnostics.join("; ")
            );
        }
        bail!(
            "COS input contained no readable conversation sessions; {}",
            diagnostics.join("; ")
        );
    }
    if collection_gaps > 0 {
        for occurrence in &mut occurrences {
            occurrence.collection_gaps = collection_gaps;
            occurrence.notes.push(format!(
                "the supplied input collection has {} member coverage gap(s)",
                collection_gaps
            ));
        }
    }
    let observation = observation_revision(&observation_parts);
    for (ordinal, occurrence) in occurrences.iter_mut().enumerate() {
        occurrence.ordinal = ordinal;
        occurrence.session.occurrence = Some(format!(
            "input:v2:{}:{}:{}:{}",
            encode_component(&observation),
            encode_component("cos"),
            encode_component(&occurrence.member),
            ordinal,
        ));
    }
    Ok(InputDataset {
        scanned,
        occurrences,
        artifacts: Vec::new(),
        observation,
        diagnostics,
        scan_truncated: scan_truncated || !identity_complete,
        identity_coverage_complete: identity_complete,
    })
}

struct ProjectedCosMessage {
    text: String,
    parts: Vec<ContentPart>,
    artifacts: Vec<ArtifactReference>,
    coverage: Option<ContentCoverage>,
}

fn project_cos_message(
    raw_text: &str,
    record: &Value,
    record_kind: &str,
    pointer: &str,
    reference: &RecordRef,
) -> ProjectedCosMessage {
    let projected = dil::project_text_message(raw_text, &Value::Null, pointer);
    let mut text = projected.text;
    let mut parts = projected.parts;
    let mut artifacts = projected.artifacts;
    let mut used_encoded_widget = projected.used_encoded_widget;

    let has_chart_artifact = artifacts.iter().any(|artifact| artifact.kind == "chart");
    let mut seen_svg_exact = HashSet::new();
    let mut seen_svg_text_sigs = Vec::new();

    for artifact in &artifacts {
        if artifact.kind == "svg" {
            if let Some(body) = &artifact.body {
                record_seen_svg(&body.text, &mut seen_svg_exact, &mut seen_svg_text_sigs);
            }
        }
    }
    extract_fenced_svgs(
        &text,
        pointer,
        &mut seen_svg_exact,
        &mut seen_svg_text_sigs,
        &mut parts,
        &mut artifacts,
        &mut used_encoded_widget,
    );

    if let Some(html) = record
        .pointer("/renderedHtml/text")
        .and_then(Value::as_str)
        .filter(|html| !html.is_empty())
    {
        extract_rendered_html_visuals(
            html,
            pointer,
            has_chart_artifact,
            &mut text,
            &mut seen_svg_exact,
            &mut seen_svg_text_sigs,
            &mut parts,
            &mut artifacts,
            &mut used_encoded_widget,
        );
    }

    extract_cos_references(record, pointer, &mut parts, &mut artifacts);

    for (artifact_index, artifact) in artifacts.iter_mut().enumerate() {
        stamp_artifact_ref(artifact, reference, pointer, artifact_index);
    }

    let coverage = if parts.is_empty() {
        None
    } else {
        let mut all_parts = Vec::with_capacity(parts.len() + 1);
        all_parts.push(ContentPart::Text {
            text: text.clone(),
            source_field: "message.text".to_owned(),
            native_kind: record_kind.to_owned(),
            record_ref: None,
        });
        for mut part in parts {
            stamp_part_artifact_ref(&mut part, reference, pointer);
            all_parts.push(part);
        }
        for (content_part_index, part) in all_parts.iter_mut().enumerate() {
            part.set_record_ref_part(reference.clone(), content_part_index);
        }
        let retained_parts = all_parts.len();
        parts = all_parts;
        Some(ContentCoverage {
            carrier: if used_encoded_widget {
                ContentCarrier::EncodedWidget
            } else {
                ContentCarrier::RecordedReference
            },
            availability: if used_encoded_widget {
                ContentAvailability::RetainedBody
            } else {
                ContentAvailability::ReferenceOnly
            },
            retained_parts,
            omitted_parts: 0,
            omitted_reason: None,
        })
    };

    ProjectedCosMessage {
        text,
        parts,
        artifacts,
        coverage,
    }
}

fn stamp_artifact_ref(
    artifact: &mut ArtifactReference,
    base: &RecordRef,
    fallback_pointer: &str,
    part_index: usize,
) {
    let existing_pointer = artifact
        .source
        .as_ref()
        .and_then(|source| source.pointer.clone())
        .unwrap_or_else(|| fallback_pointer.to_owned());
    let existing_native_id = artifact
        .source
        .as_ref()
        .and_then(|source| source.native_id.clone())
        .or_else(|| base.native_id.clone());
    artifact.source = Some(RecordRef {
        domain: base.domain.clone(),
        revision: base.revision.clone(),
        span: base.span,
        native_id: existing_native_id,
        part_index,
        content_part_index: None,
        pointer: Some(existing_pointer),
    });
}

fn stamp_part_artifact_ref(part: &mut ContentPart, base: &RecordRef, fallback_pointer: &str) {
    match part {
        ContentPart::StructuredArtifact {
            reference: Some(artifact),
            ..
        }
        | ContentPart::MediaReference {
            reference: artifact,
            ..
        }
        | ContentPart::FileReference {
            reference: artifact,
            ..
        } => {
            let part_index = artifact
                .source
                .as_ref()
                .map_or(0, |source| source.part_index);
            stamp_artifact_ref(artifact, base, fallback_pointer, part_index);
        }
        _ => {}
    }
}

fn cos_artifact(kind: &str, origin: &str, pointer: &str, part_index: usize) -> ArtifactReference {
    ArtifactReference {
        kind: kind.to_owned(),
        origin: Some(origin.to_owned()),
        source: Some(RecordRef {
            domain: "input-pending".to_owned(),
            revision: None,
            span: None,
            native_id: None,
            pointer: Some(pointer.to_owned()),
            part_index,
            content_part_index: None,
        }),
        ..ArtifactReference::default()
    }
}

fn record_seen_svg(
    svg: &str,
    seen_exact: &mut HashSet<String>,
    seen_text_sigs: &mut Vec<BTreeSet<String>>,
) {
    seen_exact.insert(svg.trim().to_owned());
    let sig = svg_text_signature(svg);
    if sig.len() >= 2 {
        seen_text_sigs.push(sig);
    }
}

fn is_duplicate_svg(
    svg: &str,
    seen_exact: &HashSet<String>,
    seen_text_sigs: &[BTreeSet<String>],
) -> bool {
    if seen_exact.contains(svg.trim()) {
        return true;
    }
    let sig = svg_text_signature(svg);
    if sig.len() >= 2 && seen_text_sigs.iter().any(|existing| existing == &sig) {
        return true;
    }
    false
}

fn svg_text_signature(svg: &str) -> BTreeSet<String> {
    let lower = svg.to_ascii_lowercase();
    let mut nodes = BTreeSet::new();
    let mut cursor = 0usize;
    let mut steps = 0usize;
    while let Some(rel) = lower[cursor..].find("<text") {
        steps += 1;
        if steps > 512 {
            break;
        }
        let start = cursor + rel;
        let next = lower.as_bytes().get(start + 5).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')) {
            cursor = start + 5;
            continue;
        }
        let Some(open_end) = find_html_tag_end(svg, start) else {
            break;
        };
        let Some(close_rel) = lower[open_end + 1..].find("</text>") else {
            break;
        };
        let inner = &svg[open_end + 1..open_end + 1 + close_rel];
        let plain = strip_html_tags(inner)
            .replace("&minus;", "-")
            .replace(['\u{2212}', '\u{2013}', '\u{2014}'], "-")
            .replace(['\u{2018}', '\u{2019}'], "'")
            .replace(['\u{201C}', '\u{201D}'], "\"");
        let collapsed: String = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            nodes.insert(collapsed);
        }
        cursor = open_end + 1 + close_rel + "</text>".len();
    }
    nodes
}

fn extract_fenced_svgs(
    text: &str,
    pointer: &str,
    seen_exact: &mut HashSet<String>,
    seen_text_sigs: &mut Vec<BTreeSet<String>>,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    used_encoded_widget: &mut bool,
) {
    let mut in_svg_fence = false;
    let mut current = String::new();
    let mut idx = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !in_svg_fence {
            if let Some(rest) = trimmed.strip_prefix("```") {
                let lang = rest.trim().to_ascii_lowercase();
                if lang == "svg" {
                    in_svg_fence = true;
                    current.clear();
                }
            }
        } else if trimmed.starts_with("```") {
            in_svg_fence = false;
            let raw = current.trim();
            if raw.len() <= MAX_RENDERED_SVG_BYTES {
                let lower = raw.to_ascii_lowercase();
                if lower.starts_with("<svg") && lower.contains("</svg>") {
                    let normalized = dil::normalize_svg_markup(raw);
                    if !is_duplicate_svg(&normalized, seen_exact, seen_text_sigs) {
                        record_seen_svg(&normalized, seen_exact, seen_text_sigs);
                        let source_field = format!("message.text#fenced-svg[{idx}]");
                        let art_pointer = format!("{pointer}#fenced-svg[{idx}]");
                        idx += 1;
                        *used_encoded_widget = true;
                        push_cos_svg_artifact(
                            &normalized,
                            None,
                            "cos-message-text",
                            "cos-fenced-svg",
                            &source_field,
                            &art_pointer,
                            parts,
                            artifacts,
                        );
                    }
                }
            }
            current.clear();
        } else {
            if current.len().saturating_add(line.len()) < MAX_RENDERED_SVG_BYTES {
                current.push_str(line);
                current.push('\n');
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_cos_svg_artifact(
    normalized_svg: &str,
    label: Option<String>,
    origin: &str,
    native_kind: &str,
    source_field: &str,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let svg_number = artifacts.iter().filter(|a| a.kind == "svg").count() + 1;
    let mut artifact = cos_artifact("svg", origin, pointer, artifacts.len());
    artifact.identity = Some(format!("svg-{svg_number}"));
    artifact.action = label;
    artifact.bytes = Some(normalized_svg.len() as u64);
    artifact.body = Some(content::bounded_text(
        normalized_svg,
        MAX_ARTIFACT_BODY_CHARS,
    ));
    artifact.body_availability = Some(ContentAvailability::RetainedBody);
    if parts.len() < MAX_EXTRACTED_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(&json!({
                "kind": "svg",
                "identity": artifact.identity,
                "label": artifact.action,
                "bytes": normalized_svg.len(),
            })),
            source_field: source_field.to_owned(),
            native_kind: native_kind.to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
    }
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact);
    }
}

fn floor_char_boundary(input: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    &input[..floor_char_boundary(input, max_bytes)]
}

#[allow(clippy::too_many_arguments)]
fn extract_rendered_html_visuals(
    raw_html: &str,
    pointer: &str,
    has_chart_artifact: bool,
    text: &mut String,
    seen_svg_exact: &mut HashSet<String>,
    seen_svg_text_sigs: &mut Vec<BTreeSet<String>>,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
    used_encoded_widget: &mut bool,
) {
    let html = truncate_utf8(raw_html, MAX_RENDERED_HTML_SCAN_BYTES);
    let lower = html.to_ascii_lowercase();
    let mut visual_count = 0usize;

    // 1. Extract `<img ... src="data:image/svg+xml..." ...>` diagrams (e.g. DIL `data-d-component="svg"`).
    let mut cursor = 0usize;
    let mut steps = 0usize;
    let mut data_svg_idx = 0usize;
    while let Some(rel) = lower[cursor..].find("<img") {
        steps += 1;
        if steps > MAX_HTML_SCAN_ITERATIONS || visual_count >= MAX_RENDERED_VISUALS_PER_MESSAGE {
            break;
        }
        let start = cursor + rel;
        let next = lower.as_bytes().get(start + 4).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')) {
            cursor = start + 4;
            continue;
        }
        let Some(tag_end) = find_html_tag_end(html, start) else {
            break;
        };
        let tag = &html[start..=tag_end];
        cursor = tag_end + 1;
        let Some(src) = extract_html_attr(tag, "src") else {
            continue;
        };
        let Some(svg) = decode_svg_data_uri(&src) else {
            continue;
        };
        if is_duplicate_svg(&svg, seen_svg_exact, seen_svg_text_sigs) {
            continue;
        }
        record_seen_svg(&svg, seen_svg_exact, seen_svg_text_sigs);
        let label = extract_html_attr(tag, "alt")
            .filter(|alt| !alt.trim().is_empty())
            .or_else(|| nearby_html_caption(html, &lower, tag_end + 1));
        let source_field = format!("renderedHtml.text#svg[{data_svg_idx}]");
        let art_pointer = format!("{pointer}#renderedHtml/svg[{data_svg_idx}]");
        data_svg_idx += 1;
        visual_count += 1;
        *used_encoded_widget = true;
        push_cos_svg_artifact(
            &svg,
            label.clone(),
            "cos-rendered-html",
            "cos-rendered-svg",
            &source_field,
            &art_pointer,
            parts,
            artifacts,
        );
        append_svg_block(text, &svg, label.as_deref());
    }

    // 2. Extract non-icon inline `<svg>...</svg>` elements (e.g. rendered Recharts when no `charts_widget_v2`
    //    JSON was present, or standalone visual diagrams).
    cursor = 0;
    steps = 0;
    let mut inline_svg_idx = 0usize;
    while let Some(rel) = lower[cursor..].find("<svg") {
        steps += 1;
        if steps > MAX_HTML_SCAN_ITERATIONS || visual_count >= MAX_RENDERED_VISUALS_PER_MESSAGE {
            break;
        }
        let start = cursor + rel;
        let next = lower.as_bytes().get(start + 4).copied();
        if !matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')) {
            cursor = start + 4;
            continue;
        }
        let Some(open_end) = find_html_tag_end(html, start) else {
            break;
        };
        let Some(close_end) = find_matching_svg_close(&lower, open_end + 1) else {
            cursor = open_end + 1;
            continue;
        };
        cursor = close_end;
        if close_end - start > MAX_RENDERED_SVG_BYTES {
            continue;
        }
        let open_tag = &html[start..=open_end];
        let body = &html[open_end + 1..close_end - "</svg>".len()];
        if !is_visual_inline_svg(open_tag, body, has_chart_artifact) {
            continue;
        }
        let normalized = dil::normalize_svg_markup(&html[start..close_end]);
        if is_duplicate_svg(&normalized, seen_svg_exact, seen_svg_text_sigs) {
            continue;
        }
        record_seen_svg(&normalized, seen_svg_exact, seen_svg_text_sigs);
        let label = extract_html_attr(open_tag, "aria-label")
            .filter(|label| !label.trim().is_empty())
            .or_else(|| nearby_html_caption(html, &lower, close_end));
        let source_field = format!("renderedHtml.text#inline-svg[{inline_svg_idx}]");
        let art_pointer = format!("{pointer}#renderedHtml/inline-svg[{inline_svg_idx}]");
        inline_svg_idx += 1;
        visual_count += 1;
        *used_encoded_widget = true;
        push_cos_svg_artifact(
            &normalized,
            label.clone(),
            "cos-rendered-html",
            "cos-rendered-svg",
            &source_field,
            &art_pointer,
            parts,
            artifacts,
        );
        append_svg_block(text, &normalized, label.as_deref());
    }

    // 3. Extract embedded search/inline image references from `data-d-component="image"` containers.
    let mut seen_img_urls = HashSet::new();
    let mut image_idx = 0usize;
    cursor = 0;
    steps = 0;
    while let Some(rel) = lower[cursor..].find("data-d-component=\"image\"") {
        steps += 1;
        if steps > MAX_HTML_SCAN_ITERATIONS || image_idx >= MAX_RENDERED_IMAGES_PER_MESSAGE {
            break;
        }
        let marker = cursor + rel;
        let window_start = marker + "data-d-component=\"image\"".len();
        let next_marker = lower[window_start..]
            .find("data-d-component=\"image\"")
            .map_or(html.len(), |offset| window_start + offset);
        let window_end =
            floor_char_boundary(&lower, next_marker.min(window_start.saturating_add(4_096)));
        cursor = window_start;
        let mut img_cur = window_start;
        while img_cur < window_end {
            let Some(img_rel) = lower[img_cur..window_end].find("<img") else {
                break;
            };
            let img_start = img_cur + img_rel;
            let Some(img_end) = find_html_tag_end(html, img_start) else {
                break;
            };
            img_cur = img_end + 1;
            let tag = &html[img_start..=img_end];
            let Some(src) = extract_html_attr(tag, "src") else {
                continue;
            };
            let src_lower = src.to_ascii_lowercase();
            if !(src_lower.starts_with("https://") || src_lower.starts_with("http://"))
                || src_lower.contains("google.com/s2/favicons")
                || src_lower.contains("gstatic.com/favicon")
            {
                continue;
            }
            if !seen_img_urls.insert(src.clone()) {
                continue;
            }
            let alt = extract_html_attr(tag, "alt").filter(|alt| !alt.trim().is_empty());
            let source_field = format!("renderedHtml.text#image[{image_idx}]");
            let art_pointer = format!("{pointer}#renderedHtml/image[{image_idx}]");
            image_idx += 1;
            let mut artifact =
                cos_artifact("image", "cos-rendered-html", &art_pointer, artifacts.len());
            artifact.uri = Some(src);
            artifact.action = alt;
            artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
            if parts.len() < MAX_EXTRACTED_PARTS {
                parts.push(ContentPart::MediaReference {
                    reference: artifact,
                    source_field,
                    native_kind: "cos-rendered-image".to_owned(),
                    record_ref: None,
                });
            }
            break;
        }
    }
}

fn append_svg_block(text: &mut String, svg: &str, label: Option<&str>) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    if let Some(label) = label.filter(|label| !label.is_empty() && !text.contains(*label)) {
        text.push_str(label);
        text.push('\n');
    }
    text.push_str("```svg\n");
    text.push_str(svg);
    if !svg.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("```");
}

fn find_html_tag_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_matching_svg_close(lower: &str, after_open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = after_open;
    let mut steps = 0usize;
    while cursor < lower.len() {
        steps += 1;
        if steps > 512 {
            return None;
        }
        let next_open = lower[cursor..].find("<svg").map(|rel| cursor + rel);
        let next_close = lower[cursor..].find("</svg>").map(|rel| cursor + rel);
        match (next_open, next_close) {
            (_, None) => return None,
            (Some(open), Some(close)) if open < close => {
                let next = lower.as_bytes().get(open + 4).copied();
                if matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')) {
                    depth += 1;
                }
                cursor = open + 4;
            }
            (_, Some(close)) => {
                depth -= 1;
                let end = close + "</svg>".len();
                if depth == 0 {
                    return Some(end);
                }
                cursor = end;
            }
        }
    }
    None
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", attr_name.to_ascii_lowercase());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let pos = cursor + rel;
        let preceded_by_ws = pos > 0 && lower.as_bytes()[pos - 1].is_ascii_whitespace();
        let val_start = pos + needle.len();
        if !preceded_by_ws {
            cursor = val_start;
            continue;
        }
        let bytes = tag.as_bytes();
        let quote = bytes.get(val_start).copied()?;
        if quote != b'"' && quote != b'\'' {
            cursor = val_start;
            continue;
        }
        let inner_start = val_start + 1;
        let close_rel = tag[inner_start..].find(quote as char)?;
        return Some(decode_html_entities(
            &tag[inner_start..inner_start + close_rel],
        ));
    }
    None
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_html_entities(&out)
}

fn nearby_html_caption(html: &str, lower: &str, after_pos: usize) -> Option<String> {
    if after_pos >= lower.len() || !lower.is_char_boundary(after_pos) {
        return None;
    }
    let window_end = floor_char_boundary(lower, after_pos.saturating_add(512));
    if window_end <= after_pos {
        return None;
    }
    let rel = lower[after_pos..window_end].find("data-d-component=\"caption\"")?;
    let cap_pos = after_pos + rel;
    let open_end = find_html_tag_end(html, cap_pos)?;
    if open_end + 1 >= window_end {
        return None;
    }
    let close_rel = lower[open_end + 1..window_end].find("</")?;
    let text = strip_html_tags(&html[open_end + 1..open_end + 1 + close_rel]);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_svg_data_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.len() < "data:image/svg+xml,".len()
        || !trimmed.as_bytes()[.."data:image/svg+xml".len()]
            .eq_ignore_ascii_case(b"data:image/svg+xml")
    {
        return None;
    }
    let (header, payload) = trimmed.split_once(',')?;
    let decoded = if header.to_ascii_lowercase().contains(";base64") {
        if payload.len() > (MAX_RENDERED_SVG_BYTES * 4 / 3) + 64 {
            return None;
        }
        let compact: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(compact)
            .ok()?;
        if bytes.len() > MAX_RENDERED_SVG_BYTES {
            return None;
        }
        String::from_utf8(bytes).ok()?
    } else {
        percent_decode_bounded(payload, MAX_RENDERED_SVG_BYTES)?
    };
    let trimmed_svg = decoded.trim();
    let lower = trimmed_svg.to_ascii_lowercase();
    if !lower.starts_with("<svg") || !lower.contains("</svg>") {
        return None;
    }
    Some(dil::normalize_svg_markup(trimmed_svg))
}

fn percent_decode_bounded(input: &str, max_bytes: usize) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(max_bytes));
    let mut i = 0usize;
    while i < bytes.len() {
        if out.len() >= max_bytes {
            return None;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_visual_inline_svg(open_tag: &str, body: &str, has_chart_artifact: bool) -> bool {
    let class_lower = extract_html_attr(open_tag, "class")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if class_lower.contains("recharts-surface") {
        return !has_chart_artifact;
    }
    if class_lower.contains("icon-")
        || class_lower.contains("inlineicon-")
        || class_lower.contains("text-file-")
        || class_lower
            .split_whitespace()
            .any(|token| matches!(token, "size-3" | "size-4" | "size-5"))
    {
        return false;
    }
    let width_attr = extract_html_attr(open_tag, "width");
    let height_attr = extract_html_attr(open_tag, "height");
    if width_attr.as_deref() == Some("1em") || height_attr.as_deref() == Some("1em") {
        return false;
    }
    let mut max_dim = 0.0_f64;
    if let Some(w) = width_attr.as_deref().and_then(parse_svg_px) {
        max_dim = max_dim.max(w);
    }
    if let Some(h) = height_attr.as_deref().and_then(parse_svg_px) {
        max_dim = max_dim.max(h);
    }
    if let Some(vb) = extract_html_attr(open_tag, "viewBox") {
        let nums: Vec<f64> = vb
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if nums.len() == 4 {
            max_dim = max_dim.max(nums[2]).max(nums[3]);
        }
    }
    if max_dim < 64.0 {
        return false;
    }
    let body_lower = body.to_ascii_lowercase();
    if body_lower.contains("<text") {
        return true;
    }
    let primitives = [
        "<path",
        "<rect",
        "<circle",
        "<line",
        "<polygon",
        "<polyline",
        "<ellipse",
    ]
    .iter()
    .map(|tag| body_lower.matches(tag).count())
    .sum::<usize>();
    primitives >= 5
}

fn parse_svg_px(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    numeric.parse::<f64>().ok()
}

fn extract_cos_references(
    record: &Value,
    pointer: &str,
    parts: &mut Vec<ContentPart>,
    artifacts: &mut Vec<ArtifactReference>,
) {
    let Some(entries) = record.get("references").and_then(Value::as_array) else {
        return;
    };
    if entries.is_empty() {
        return;
    }
    let mut citations = Vec::new();
    let mut omitted = 0usize;
    let mut descriptor_truncated = false;
    for entry in entries {
        let Some(sources_arr) = entry.get("sources").and_then(Value::as_array) else {
            continue;
        };
        if sources_arr.is_empty() {
            continue;
        }
        if citations.len() >= MAX_ARTIFACT_REFERENCES {
            omitted = omitted.saturating_add(1);
            continue;
        }
        let index = entry
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let mut sources = Vec::new();
        let mut omitted_sources = 0usize;
        let mut first_uri = None;
        let mut first_title = None;
        for src in sources_arr {
            let url = src
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty());
            let title = src
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            let label = src
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if url.is_none() && title.is_none() {
                continue;
            }
            if sources.len() >= MAX_ARTIFACT_REFERENCES {
                omitted_sources = omitted_sources.saturating_add(1);
                continue;
            }
            let uri_b =
                url.map(|u| content::bounded_text_bytes(u, content::MAX_CITATION_FIELD_BYTES));
            let title_b =
                title.map(|t| content::bounded_text_bytes(t, content::MAX_CITATION_FIELD_BYTES));
            let kind_b =
                label.map(|s| content::bounded_text_bytes(s, content::MAX_CITATION_FIELD_BYTES));
            descriptor_truncated |= uri_b.as_ref().is_some_and(|b| b.truncated)
                || title_b.as_ref().is_some_and(|b| b.truncated)
                || kind_b.as_ref().is_some_and(|b| b.truncated);
            if first_uri.is_none() {
                first_uri = uri_b.clone();
            }
            if first_title.is_none() {
                first_title = title_b.clone();
            }
            sources.push(ArtifactCitationSource {
                kind: kind_b,
                uri: uri_b,
                title: title_b,
                start: None,
                end: None,
                sources: Vec::new(),
                omitted_sources: 0,
                source_traversal_incomplete: false,
            });
        }
        if sources.is_empty() {
            continue;
        }
        citations.push(ArtifactCitation {
            kind: Some(BoundedText {
                text: "cos-reference".to_owned(),
                chars: "cos-reference".len(),
                truncated: false,
            }),
            uri: first_uri,
            title: first_title,
            start: index,
            end: None,
            sources,
            omitted_sources,
            source_traversal_incomplete: false,
        });
    }
    if citations.is_empty() {
        return;
    }
    let art_pointer = format!("{pointer}#references");
    let mut artifact = cos_artifact(
        "cos-citations",
        "cos-message-references",
        &art_pointer,
        artifacts.len(),
    );
    artifact.citation_count = Some(citations.len());
    artifact.citations = citations;
    artifact.omitted_citations = omitted;
    artifact.descriptor_truncated = descriptor_truncated;
    artifact.body_availability = Some(ContentAvailability::ReferenceOnly);
    if parts.len() < MAX_EXTRACTED_PARTS {
        parts.push(ContentPart::StructuredArtifact {
            descriptor: content::bounded_shape(&json!({
                "kind": "cos-citations",
                "citation_count": artifact.citation_count,
                "omitted_citations": artifact.omitted_citations,
            })),
            source_field: "references".to_owned(),
            native_kind: "cos-citations".to_owned(),
            reference: Some(artifact.clone()),
            record_ref: None,
        });
    }
    if artifacts.len() < MAX_ARTIFACT_REFERENCES {
        artifacts.push(artifact);
    }
}

fn normalize_native_image(
    record: &Value,
    session_path: &Path,
    member: &str,
    span: ByteSpan,
    revision: String,
) -> (Turn, Vec<ArtifactReference>) {
    let asset_id = record["providerAssetId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let message_id = record["messageId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let native_id = message_id.clone().or_else(|| asset_id.clone());
    let width = record["width"].as_u64();
    let height = record["height"].as_u64();
    let provider_role = record["providerRole"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let provider_status = record["providerStatus"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let preview_status = record["previewStatus"].as_str().filter(|s| !s.is_empty());
    let preview_error = record["previewError"].as_str().filter(|s| !s.is_empty());
    let ts = cos_time(&record["authoredAt"]).or_else(|| cos_time(&record["time"]));

    let mut details = Vec::new();
    if let (Some(w), Some(h)) = (width, height) {
        details.push(format!("{w}x{h}"));
    }
    if let Some(status) = provider_status.as_deref() {
        details.push(format!("status: {status}"));
    }
    if let Some(preview) = preview_status {
        match preview_error {
            Some(err) => details.push(format!("preview: {preview} ({err})")),
            None => details.push(format!("preview: {preview}")),
        }
    }
    let detail_str = details.join("; ");
    let summary = match (asset_id.as_deref(), detail_str.is_empty()) {
        (Some(id), false) => format!("[native image {id}: {detail_str}]"),
        (Some(id), true) => format!("[native image {id}]"),
        (None, false) => format!("[native image: {detail_str}]"),
        (None, true) => "[native image]".to_owned(),
    };

    let pointer = format!("/{member}");
    let reference = RecordRef {
        domain: format!("cos-session:{}", session_path.display()),
        revision: Some(revision),
        span: Some(span),
        native_id: native_id.clone(),
        part_index: 0,
        content_part_index: None,
        pointer: Some(pointer),
    };
    let artifact = ArtifactReference {
        kind: "cos-native-image".to_owned(),
        reference: asset_id.clone(),
        identity: asset_id,
        origin: Some("cos-native-image".to_owned()),
        author: provider_role,
        completion: provider_status,
        timestamp: ts,
        action: (!detail_str.is_empty()).then_some(detail_str),
        body_availability: Some(ContentAvailability::ReferenceOnly),
        source: Some(reference.clone()),
        ..ArtifactReference::default()
    };
    let mut part = ContentPart::MediaReference {
        reference: artifact.clone(),
        source_field: "native_image".to_owned(),
        native_kind: "cos-native-image".to_owned(),
        record_ref: None,
    };
    part.set_record_ref_part(reference.clone(), 0);
    let turn = Turn {
        origin: None,
        text_truncated: None,
        text_chars: None,
        context_event: None,
        model: None,
        role: Role::Tool,
        kind: TurnKind::Tool,
        text: summary,
        ts,
        ordinal: 0,
        native_id,
        request_turn_id: record["turnId"].as_str().map(str::to_owned),
        metadata: None,
        record_ref: Some(reference),
        channel: record["providerChannel"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        recipient: None,
        parts: vec![part],
        coverage: Some(ContentCoverage {
            carrier: ContentCarrier::RecordedReference,
            availability: ContentAvailability::ReferenceOnly,
            retained_parts: 1,
            omitted_parts: 0,
            omitted_reason: None,
        }),
        tool: None,
    };
    (turn, vec![artifact])
}

#[cfg(test)]
pub(super) fn refuses_non_regular_file(
    path: &Path,
    budget: &Budget,
    options: &InputOptions,
) -> bool {
    let mut observations = Vec::new();
    matches!(
        cos_file(path, budget, options, &mut observations),
        Err(CosFileError::Refused(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_html_image_window_snaps_multibyte_utf8_boundary() {
        let img_tag = "><img src=\"https://example.test/pic.png\" alt=\"Chart\">";
        let pad = "a".repeat(4_095 - img_tag.len());
        let html = format!("<div data-d-component=\"image\"{img_tag}{pad}\u{00E9}tail</div>");
        let mut text = String::new();
        let mut seen_svg_exact = HashSet::new();
        let mut seen_svg_text_sigs = Vec::new();
        let mut parts = Vec::new();
        let mut artifacts = Vec::new();
        let mut used_encoded_widget = false;

        extract_rendered_html_visuals(
            &html,
            "/messages/m1.json",
            false,
            &mut text,
            &mut seen_svg_exact,
            &mut seen_svg_text_sigs,
            &mut parts,
            &mut artifacts,
            &mut used_encoded_widget,
        );

        assert_eq!(parts.len(), 1);
        match &parts[0] {
            ContentPart::MediaReference { reference, .. } => {
                assert_eq!(
                    reference.uri.as_deref(),
                    Some("https://example.test/pic.png")
                );
                assert_eq!(reference.action.as_deref(), Some("Chart"));
            }
            other => panic!("expected MediaReference part, got {other:?}"),
        }
    }

    #[test]
    fn nearby_html_caption_snaps_multibyte_utf8_boundary() {
        let pad = "a".repeat(511);
        let html = format!("<svg></svg>{pad}\u{00E9}tail");
        let lower = html.to_ascii_lowercase();
        assert_eq!(
            nearby_html_caption(&html, &lower, "<svg></svg>".len()),
            None
        );

        let caption = "<div data-d-component=\"caption\">Figure 1</div>";
        let caption_pad = "a".repeat(511 - caption.len());
        let with_caption = format!("<svg></svg>{caption}{caption_pad}\u{00E9}tail");
        let with_caption_lower = with_caption.to_ascii_lowercase();
        assert_eq!(
            nearby_html_caption(&with_caption, &with_caption_lower, "<svg></svg>".len()).as_deref(),
            Some("Figure 1")
        );

        let unclosed_in_window = format!(
            "<svg></svg>{}<div data-d-component=\"caption\" title=\"{}\">Late</div>",
            "x".repeat(480),
            "y".repeat(60)
        );
        let unclosed_lower = unclosed_in_window.to_ascii_lowercase();
        assert_eq!(
            nearby_html_caption(&unclosed_in_window, &unclosed_lower, "<svg></svg>".len()),
            None
        );
    }
}
