//! Read-only, bounded import of Chat on Steroids' observed ChatGPT messages.
//!
//! COS persists sessions in `sessions/<cos-id>/meta.json` and
//! `sessions/<cos-id>/messages/<opaque>.json`. These files are *observations*;
//! opening an old chat does not prove every historical message was captured.
//! Never claim an account export or a complete native conversation graph.

use super::*;
use std::fs::{self, File};
use std::io::{self, Read};

const OBSERVATION_GAP: &str = "cos-observation-only: history not observed by COS is unknown";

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
        "Turns are in COS observation sequence order; this need not equal the original ChatGPT message order.".to_owned(),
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
                match record.value["kind"].as_str() {
                    Some("user_message" | "assistant_message") => {}
                    Some("tool_call") => continue, // COS tool-call metadata is not provider-authored conversation text.
                    Some("native_image") => {
                        gap(
                            span,
                            format!("{member}: native-image-not-imported"),
                            &mut gaps,
                        );
                        continue;
                    }
                    _ => {
                        gap(span, format!("{member}: unrecognized-kind"), &mut gaps);
                        continue;
                    }
                }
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
                let kind = if record.value["kind"] == "user_message" {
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
                    pointer: Some(pointer),
                };
                let truncated = record.value["message"]["truncated"].as_bool() == Some(true);
                let chars = record.value["message"]["chars"]
                    .as_u64()
                    .and_then(|c| usize::try_from(c).ok());
                message_records.push((
                    record.value["seq"].as_u64(),
                    member,
                    Turn {
                        origin: None,
                        text_truncated: truncated.then_some(true),
                        text_chars: if truncated { chars } else { None },
                        context_event: None,
                        model: None,
                        role,
                        kind,
                        text: text.to_owned(),
                        ts,
                        ordinal: 0,
                        native_id: Some(message_id.to_owned()),
                        request_turn_id: record.value["turnId"].as_str().map(str::to_owned),
                        metadata: None,
                        record_ref: Some(reference),
                        channel: None,
                        recipient: None,
                        parts: Vec::new(),
                        coverage: None,
                        tool: None,
                    },
                    span,
                    record.digest,
                ));
            }
        }
    }
    message_records.sort_by(|a, b| {
        a.0.unwrap_or(u64::MAX)
            .cmp(&b.0.unwrap_or(u64::MAX))
            .then(a.1.cmp(&b.1))
    });
    for (_, _, mut turn, span, digest) in message_records {
        turn.ordinal = turns.len();
        turns.push(turn);
        read_spans.push(span);
        read_hashes.push(digest);
    }
    if turns.is_empty() {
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
        projection_options: vec!["format=cos".to_owned(), "coverage=observed".to_owned()],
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
        artifacts: Vec::new(),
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
