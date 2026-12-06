//! Read-only, bounded import of Chat on Steroids' observed ChatGPT messages.
//!
//! COS persists sessions in `sessions/<cos-id>/meta.json` and
//! `sessions/<cos-id>/messages/<opaque>.json`. These files are *observations*;
//! opening an old chat does not prove every historical message was captured.
//! Never claim an account export or a complete native conversation graph.

use super::*;
use std::fs;
use std::io::Read;

const OBSERVATION_GAP: &str = "cos-observation-only: history not observed by COS is unknown";

struct FileObservation {
    value: Value,
    len: u64,
    digest: String,
    revision: String,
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

fn cos_file(
    path: &Path,
    budget: &Budget,
    options: &InputOptions,
    observations: &mut Vec<String>,
) -> Result<FileObservation> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        bail!("COS record is a symlink: {}", path.display());
    }
    let file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open COS record {}", path.display()))?;
    let metadata = file.metadata()?;
    let len = metadata.len();
    if len > options.record_bytes {
        bail!("COS record {} exceeds record-byte bound", path.display());
    }
    budget.add_members(1)?;
    budget.charge_scan(len)?;
    budget.charge_decoded(len)?;
    if !budget.reserve_resident(len) {
        bail!("COS record {} exceeds resident-byte bound", path.display());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    let mut reader = file.take(len.saturating_add(1));
    reader.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        bail!("COS record {} changed while reading", path.display());
    }
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("decode COS record {}", path.display()))?;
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

fn session_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let kind = fs::symlink_metadata(root)?.file_type();
    if !kind.is_dir() || kind.is_symlink() {
        bail!("COS input must be a real directory: {}", root.display());
    }
    if root.join("meta.json").exists() {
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

fn session_record(
    path: &Path,
    root: &Path,
    options: &InputOptions,
    budget: &Budget,
    observations: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
    identity_complete: &mut bool,
) -> Result<Option<InputOccurrence>> {
    let observation_start = observations.len();
    let meta = match cos_file(&path.join("meta.json"), budget, options, observations) {
        Ok(meta) => meta,
        Err(error) if budget.exhausted() => return Err(error),
        Err(error) => {
            *identity_complete = false;
            diagnostics.push(format!(
                "{}: unreadable COS metadata: {error:#}",
                path.display()
            ));
            return Ok(None);
        }
    };
    let Some(id) = meta.value["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
    else {
        // Metadata was read completely: this COS session has no native chat ID,
        // so it cannot hide an ID the caller may be looking for.
        diagnostics.push(format!("{}: missing COS conversationId", path.display()));
        return Ok(None);
    };
    if let Some(chat_ids) = meta.value["chatIds"].as_array() {
        if chat_ids
            .iter()
            .any(|chat_id| chat_id.as_str().is_some_and(|chat_id| chat_id != id))
        {
            *identity_complete = false;
            diagnostics.push(format!(
                "{}: COS metadata has conflicting chatIds",
                path.display()
            ));
            return Ok(None);
        }
    }
    let id = id.to_owned();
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
    if !dir.exists() {
        notes.push("COS messages directory is absent".to_owned());
        gap(
            ByteSpan {
                start: offset,
                end: offset,
            },
            "cos-messages-directory-missing",
            &mut gaps,
        );
    } else {
        if !fs::symlink_metadata(&dir)?.file_type().is_dir() {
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
            let file_size = fs::metadata(&file)?.len();
            let span = ByteSpan {
                start: offset,
                end: offset.saturating_add(file_size),
            };
            offset = span.end;
            let member = file.strip_prefix(path)?.to_string_lossy().to_string();
            let record = match cos_file(&file, budget, options, observations) {
                Ok(record) => record,
                Err(error) if budget.exhausted() => return Err(error),
                Err(error) => {
                    diagnostics.push(format!("{}: {error:#}", file.display()));
                    gap(
                        span,
                        format!("{member}: unreadable-or-malformed"),
                        &mut gaps,
                    );
                    continue;
                }
            };
            if record.len != file_size {
                gap(span, format!("{member}: changed-size"), &mut gaps);
                continue;
            }
            match record.value["kind"].as_str() {
                Some("user_message" | "assistant_message") => {}
                Some("tool_call") => continue, // COS tool-call metadata is not provider-authored conversation text.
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
            let ts =
                cos_time(&record.value["authoredAt"]).or_else(|| cos_time(&record.value["time"]));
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
    message_records.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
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
        last_activity_at: cos_time(&meta.value["updatedAt"]),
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
    for root in &options.paths {
        if !root.exists() {
            bail!("COS input path does not exist: {}", root.display());
        }
        for path in session_paths(root)? {
            if budget.exhausted() {
                bail!("COS input byte budget exhausted");
            }
            if let Some(occurrence) = session_record(
                &path,
                root,
                options,
                &budget,
                &mut observation_parts,
                &mut diagnostics,
                &mut identity_complete,
            )? {
                occurrences.push(occurrence);
            }
        }
    }
    if occurrences.is_empty() {
        bail!(
            "COS input contained no readable conversation sessions; {}",
            diagnostics.join("; ")
        );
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
        scanned: occurrences.len(),
        occurrences,
        artifacts: Vec::new(),
        observation,
        diagnostics,
        scan_truncated: !identity_complete,
        identity_coverage_complete: identity_complete,
    })
}
