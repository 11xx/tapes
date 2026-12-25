//! Streamed intake contract (`tapes-intake/1`) for single-pass archival
//! ingestion of web-chat exports and COS session directories.
//!
//! Writes newline-delimited JSON header lines interleaved with exact
//! length-prefixed raw byte frames (`{"kind":"object",...,"bytes":N}\n<N raw bytes>\n`),
//! keeping resident memory bounded even on 100+ MB conversations with inlined
//! base64 media.

pub mod json_stream;
pub mod media;
pub mod project;
pub mod wire;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "zip")]
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(feature = "zip")]
use zip::ZipArchive;

use crate::input::{
    detect_container_mapping_format, exporter, is_chatgpt_exporter_json_filename, InputFormat,
};
use crate::intake::json_stream::{
    hex_sha256, parse_single_json_bounded, rebase_node_spans, stream_json_member, BudgetKind,
    JsonNode, SingleJsonOutcome, StreamLimits, StreamPiece, INLINE_RECORD_BUFFER_LIMIT,
};
use crate::intake::media::detect_media_from_bytes;
use crate::intake::project::{
    build_deep_research_report_asset, detect_json_record_route_with_hint,
    project_chatgpt_exporter_flat_json, project_cos_conversation,
    project_exporter_normalized_document, project_mapping_conversation,
    project_perplexity_conversation, CosParsedMessage, LibraryFileAssoc, ProjectContext,
    ProjectedConversation,
};
use crate::intake::wire::{
    AssetAssociation, AssetEvent, AssetLocation, CloseEvent, CollectionGap, ContainerEvent,
    ContainerMember, IntakeBounds, IntakeStreamOptions, MemberDigest, ObjectHeader, OpenEvent,
    ScopedGap, StreamWriter, INTAKE_CONTRACT_V1, LIFT_STRING_BYTES, PROFILE_CHATGPT_EXPORTER_V1,
    PROFILE_OPENAI_MAPPING_V1, PROFILE_PERPLEXITY_V1,
};
use crate::model::ByteSpan;

const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REPORT_JSON_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXPORTER_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_INITIAL_READ_CAPACITY: usize = 64 * 1024;
const MEDIA_SNIFF_BYTES: usize = 8 * 1024;

/// Configuration for one `tapes intake` stream.
#[derive(Clone, Debug)]
pub struct IntakeOptions {
    pub paths: Vec<PathBuf>,
    pub format: InputFormat,
    pub contract: String,
    pub source_scope: Option<String>,
    pub max_record_bytes: Option<u64>,
    pub scan_bytes: Option<u64>,
    pub decoded_bytes: Option<u64>,
}

impl IntakeOptions {
    pub fn new(paths: Vec<PathBuf>, format: InputFormat) -> Self {
        Self {
            paths,
            format,
            contract: INTAKE_CONTRACT_V1.to_owned(),
            source_scope: None,
            max_record_bytes: None,
            scan_bytes: None,
            decoded_bytes: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.contract != INTAKE_CONTRACT_V1 {
            bail!(
                "unsupported intake contract {:?}; supported contracts: {INTAKE_CONTRACT_V1}",
                self.contract
            );
        }
        if self.paths.is_empty() {
            bail!("at least one --input path is required");
        }
        for (name, bound) in [
            ("max-record-bytes", self.max_record_bytes),
            ("scan-bytes", self.scan_bytes),
            ("decoded-bytes", self.decoded_bytes),
        ] {
            if bound == Some(0) {
                bail!("--{name} must be at least 1 byte (or `unlimited`)");
            }
        }
        Ok(())
    }
}

/// Execute `tapes intake` and write the complete `tapes-intake/1` stream to `writer`.
pub fn run<W: Write>(options: &IntakeOptions, writer: W) -> Result<()> {
    options.validate()?;

    // Pre-check input path existence and symlink/ZIP admission before emitting `open`.
    for path in &options.paths {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("input path does not exist: {}", path.display()))?;
        if meta.file_type().is_symlink() {
            bail!("supplied input path is a symlink: {}", path.display());
        }
        if !meta.file_type().is_dir() && !meta.file_type().is_file() {
            bail!(
                "supplied input path is not a regular file or directory: {}",
                path.display()
            );
        }
        #[cfg(not(feature = "zip"))]
        if meta.file_type().is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            bail!("ZIP input is disabled; rebuild tapes with `--features zip` to read archives");
        }
    }

    let mut runner = IntakeRunner {
        options,
        writer: StreamWriter::new(writer),
        project: ProjectContext::new(),
        next_container_seq: 1,
        next_object_seq: 1,
        scan_remaining: options.scan_bytes,
        decoded_remaining: options.decoded_bytes,
        budget_halted: None,
        member_digests: Vec::new(),
        collection_gaps: Vec::new(),
    };

    let open = OpenEvent {
        kind: "open".to_owned(),
        contract: INTAKE_CONTRACT_V1.to_owned(),
        reader: crate::reader::identity(),
        profiles: wire::supported_profiles()
            .into_iter()
            .map(|p| p.id)
            .collect(),
        bounds: IntakeBounds {
            max_record_bytes: options.max_record_bytes,
            scan_bytes: options.scan_bytes,
            decoded_bytes: options.decoded_bytes,
            lift_string_bytes: LIFT_STRING_BYTES,
        },
        options: IntakeStreamOptions {
            input_format: format_name(options.format).to_owned(),
            source_scope: options.source_scope.clone(),
        },
    };
    runner.writer.write_json_line(&open)?;

    for path in &options.paths {
        if runner.is_budget_halted() {
            break;
        }
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_dir() {
            runner.ingest_directory(path)?;
        } else {
            #[cfg(feature = "zip")]
            {
                if is_zip_file(path)? {
                    runner.ingest_zip(path)?;
                    continue;
                }
            }
            runner.ingest_plain_file(path)?;
        }
    }

    let close = CloseEvent {
        kind: "close".to_owned(),
        counts: runner.writer.counts.clone(),
        member_digests: runner.member_digests,
        gaps: runner.collection_gaps,
    };
    runner.writer.write_json_line(&close)?;
    runner.writer.flush()?;
    Ok(())
}

struct IntakeRunner<'a, W: Write> {
    options: &'a IntakeOptions,
    writer: StreamWriter<W>,
    project: ProjectContext,
    next_container_seq: u64,
    next_object_seq: u64,
    scan_remaining: Option<u64>,
    decoded_remaining: Option<u64>,
    budget_halted: Option<BudgetKind>,
    member_digests: Vec<MemberDigest>,
    collection_gaps: Vec<CollectionGap>,
}

impl<'a, W: Write> IntakeRunner<'a, W> {
    fn is_budget_halted(&self) -> bool {
        self.budget_halted.is_some()
    }

    fn record_budget_gap(
        &mut self,
        container_id: &str,
        member: Option<String>,
        span: Option<ByteSpan>,
        kind: BudgetKind,
    ) {
        self.budget_halted = Some(kind);
        self.collection_gaps.push(CollectionGap {
            container_id: container_id.to_owned(),
            member,
            span,
            reason: kind.gap_reason().to_owned(),
            detail: Some(kind.detail().to_owned()),
        });
    }

    fn alloc_container_id(&mut self) -> String {
        let id = format!("ctr-{}", self.next_container_seq);
        self.next_container_seq += 1;
        id
    }

    fn alloc_object_id(&mut self) -> String {
        let id = format!("obj-{}", self.next_object_seq);
        self.next_object_seq += 1;
        id
    }

    fn emit_projected(&mut self, projected: ProjectedConversation) -> Result<()> {
        self.writer.write_json_line(&projected.conversation)?;
        self.writer.counts.conversations += 1;
        for msg in &projected.messages {
            self.writer.write_json_line(msg)?;
            self.writer.counts.messages += 1;
        }
        for asset in &projected.assets {
            self.writer.write_json_line(asset)?;
            self.writer.counts.assets += 1;
        }
        Ok(())
    }

    fn ingest_plain_file(&mut self, path: &Path) -> Result<()> {
        let container_id = self.alloc_container_id();
        let supplied_name = path.display().to_string();
        let member_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("input")
            .to_owned();

        let is_md = exporter::is_markdown_name(&member_name);
        let is_html = exporter::is_html_name(&member_name);
        let mut raw_file = crate::backend::open_regular_file(path)
            .with_context(|| format!("open {}", path.display()))?;
        let meta_len = raw_file.metadata()?.len();
        let sniff_limit = if is_html { 32 * 1024 } else { 0 };
        let (file_bytes, file_sha256, prefix) = match hash_and_sniff_bounded(
            &mut raw_file,
            &mut self.scan_remaining,
            &mut None,
            sniff_limit,
        )? {
            BoundedHash::Ok {
                bytes,
                sha256,
                prefix,
            } => (bytes, sha256, prefix),
            BoundedHash::BudgetExhausted { kind, bytes_read } => {
                let (role, disposition_hint) = if is_md || is_html {
                    ("conversation-document", "record")
                } else {
                    ("conversation-shard", "decomposed")
                };
                let container = ContainerEvent {
                    kind: "container".to_owned(),
                    container_id: container_id.clone(),
                    supplied_name,
                    container_kind: "file".to_owned(),
                    bytes: Some(meta_len),
                    sha256: None,
                    members: vec![ContainerMember {
                        name: member_name.clone(),
                        bytes: meta_len,
                        compressed_bytes: None,
                        crc32: None,
                        role: role.to_owned(),
                        disposition_hint: disposition_hint.to_owned(),
                        mixed_conversations: false,
                        reason: None,
                    }],
                };
                self.writer.write_json_line(&container)?;
                self.writer.counts.containers += 1;
                self.record_budget_gap(
                    &container_id,
                    Some(member_name),
                    Some(ByteSpan {
                        start: 0,
                        end: bytes_read,
                    }),
                    kind,
                );
                return Ok(());
            }
        };

        let (role, disposition_hint, mixed_conversations, reason) = if is_html {
            if is_mixed_account_html(&member_name, &prefix) {
                (
                    "mixed-account-html",
                    "unretained-by-default",
                    true,
                    Some("account-wide HTML mixes multiple conversations".to_owned()),
                )
            } else {
                ("conversation-document", "record", false, None)
            }
        } else if is_md {
            ("conversation-document", "record", false, None)
        } else {
            ("conversation-shard", "decomposed", false, None)
        };

        let container = ContainerEvent {
            kind: "container".to_owned(),
            container_id: container_id.clone(),
            supplied_name,
            container_kind: "file".to_owned(),
            bytes: Some(file_bytes),
            sha256: Some(file_sha256.clone()),
            members: vec![ContainerMember {
                name: member_name.clone(),
                bytes: file_bytes,
                compressed_bytes: None,
                crc32: None,
                role: role.to_owned(),
                disposition_hint: disposition_hint.to_owned(),
                mixed_conversations,
                reason,
            }],
        };
        self.writer.write_json_line(&container)?;
        self.writer.counts.containers += 1;

        if mixed_conversations {
            return Ok(());
        }

        if (is_md || is_html)
            && matches!(
                self.options.format,
                InputFormat::Auto | InputFormat::ChatgptExporter
            )
        {
            self.ingest_exporter_document_file(path, &container_id, &member_name, is_html, false)?;
            return Ok(());
        }

        let mapping_route_hint = if is_chatgpt_exporter_json_filename(&member_name) {
            Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1))
        } else {
            None
        };
        self.ingest_json_file(path, &container_id, &member_name, mapping_route_hint, false)?;
        Ok(())
    }

    fn ingest_exporter_document_file(
        &mut self,
        path: &Path,
        container_id: &str,
        member: &str,
        is_html: bool,
        charge_scan: bool,
    ) -> Result<()> {
        let meta = fs::metadata(path)?;
        if let Some(limit) = self.options.max_record_bytes {
            if meta.len() > limit {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(ByteSpan {
                        start: 0,
                        end: meta.len(),
                    }),
                    reason: "record-bytes-bound".to_owned(),
                    detail: Some(format!("{member} exceeds --max-record-bytes")),
                });
                return Ok(());
            }
        }
        let hard_limit = self
            .options
            .max_record_bytes
            .unwrap_or(MAX_EXPORTER_DOCUMENT_BYTES)
            .min(MAX_EXPORTER_DOCUMENT_BYTES);
        let mut file = crate::backend::open_regular_file(path)?;
        let mut scan_budget = if charge_scan {
            self.scan_remaining
        } else {
            None
        };
        let read_res = read_bounded_with_budgets(
            &mut file,
            Some(hard_limit),
            &mut scan_budget,
            &mut self.decoded_remaining,
            usize::try_from(meta.len()).unwrap_or(0),
        )?;
        if charge_scan {
            self.scan_remaining = scan_budget;
        }
        match read_res {
            BoundedRead::Ok(bytes) => {
                self.ingest_exporter_document_bytes(&bytes, container_id, member, is_html)
            }
            BoundedRead::HardLimitExceeded(read_len) => {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(ByteSpan {
                        start: 0,
                        end: read_len,
                    }),
                    reason: "record-bytes-bound".to_owned(),
                    detail: Some(format!("{member} exceeds record size limit")),
                });
                Ok(())
            }
            BoundedRead::BudgetExhausted { kind, bytes_read } => {
                self.record_budget_gap(
                    container_id,
                    Some(member.to_owned()),
                    Some(ByteSpan {
                        start: 0,
                        end: bytes_read,
                    }),
                    kind,
                );
                Ok(())
            }
        }
    }

    fn ingest_exporter_document_bytes(
        &mut self,
        bytes: &[u8],
        container_id: &str,
        member: &str,
        is_html: bool,
    ) -> Result<()> {
        let declared = self.options.format == InputFormat::ChatgptExporter;
        let parsed = if is_html {
            exporter::parse_html_document(bytes, declared)
        } else {
            exporter::parse_markdown_document(bytes, declared)
        };
        let sha256 = hex_sha256(&Sha256::digest(bytes));
        let len = bytes.len() as u64;
        self.member_digests.push(MemberDigest {
            container_id: container_id.to_owned(),
            member: member.to_owned(),
            bytes: len,
            sha256: sha256.clone(),
            decomposed: false,
            complete: true,
        });
        match parsed {
            exporter::ExporterDocument::NotMatched => {
                if declared {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.to_owned(),
                        member: Some(member.to_owned()),
                        span: Some(ByteSpan { start: 0, end: len }),
                        reason: "unsupported-record-shape".to_owned(),
                        detail: Some("document did not match ChatGPT Exporter format".to_owned()),
                    });
                }
            }
            exporter::ExporterDocument::Malformed(detail) => {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(ByteSpan { start: 0, end: len }),
                    reason: "malformed-record".to_owned(),
                    detail: Some(detail),
                });
            }
            exporter::ExporterDocument::Parsed(record) => {
                let object_id = self.alloc_object_id();
                let header = ObjectHeader {
                    kind: "object".to_owned(),
                    object_id: object_id.clone(),
                    container_id: container_id.to_owned(),
                    role: "conversation-record".to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(ByteSpan { start: 0, end: len }),
                    bytes: len,
                    sha256,
                    asset_kind: None,
                    media_type: Some(
                        if is_html {
                            "text/html"
                        } else {
                            "text/markdown"
                        }
                        .to_owned(),
                    ),
                };
                self.writer.write_object_slice(&header, bytes)?;
                if let Some(projected) =
                    project_exporter_normalized_document(*record, &object_id, &mut self.project)
                {
                    self.emit_projected(projected)?;
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.to_owned(),
                        member: Some(member.to_owned()),
                        span: Some(ByteSpan { start: 0, end: len }),
                        reason: "missing-native-id".to_owned(),
                        detail: Some(
                            "ChatGPT Exporter document has no ChatGPT source URL / native id"
                                .to_owned(),
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    fn ingest_json_file(
        &mut self,
        path: &Path,
        container_id: &str,
        member: &str,
        forced_route: Option<(&'static str, &'static str)>,
        charge_scan: bool,
    ) -> Result<()> {
        let file = crate::backend::open_regular_file(path)
            .with_context(|| format!("open {}", path.display()))?;
        let limits = StreamLimits {
            max_record_bytes: self.options.max_record_bytes,
            scan_remaining: if charge_scan {
                self.scan_remaining
            } else {
                None
            },
            decoded_remaining: self.decoded_remaining,
        };
        let mut span_source = FileSpanSource {
            path: path.to_path_buf(),
            file: None,
        };
        let container_id_owned = container_id.to_owned();
        let member_owned = member.to_owned();
        let mut wrapped_decomposed = false;
        let (summary, remaining) = stream_json_member(file, limits, |piece| {
            let did_decompose = self.handle_json_piece(
                piece,
                &container_id_owned,
                &member_owned,
                forced_route,
                &mut span_source,
            )?;
            wrapped_decomposed |= did_decompose;
            Ok(())
        })?;
        if charge_scan {
            self.scan_remaining = summary.scan_remaining;
        }
        self.decoded_remaining = remaining;
        if let Some(kind) = summary.budget_exhausted {
            self.budget_halted = Some(kind);
        }
        self.member_digests.push(MemberDigest {
            container_id: container_id.to_owned(),
            member: member.to_owned(),
            bytes: summary.bytes,
            sha256: summary.sha256,
            decomposed: summary.decomposed || wrapped_decomposed,
            complete: summary.complete,
        });
        Ok(())
    }

    fn handle_json_piece(
        &mut self,
        piece: StreamPiece,
        container_id: &str,
        member: &str,
        forced_route: Option<(&'static str, &'static str)>,
        span_source: &mut dyn SpanSource,
    ) -> Result<bool> {
        match piece {
            StreamPiece::Separator {
                span,
                bytes,
                sha256,
            } => {
                let object_id = self.alloc_object_id();
                let header = ObjectHeader {
                    kind: "object".to_owned(),
                    object_id,
                    container_id: container_id.to_owned(),
                    role: "shard-separator".to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(span),
                    bytes: bytes.len() as u64,
                    sha256,
                    asset_kind: None,
                    media_type: None,
                };
                self.writer.write_object_slice(&header, &bytes)?;
                Ok(false)
            }
            StreamPiece::SkippedOversized { span, reason } => {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(span),
                    reason,
                    detail: Some(format!(
                        "{member} record at {}..{} exceeded --max-record-bytes",
                        span.start, span.end
                    )),
                });
                Ok(false)
            }
            StreamPiece::BudgetExhausted { span, kind } => {
                self.record_budget_gap(container_id, Some(member.to_owned()), Some(span), kind);
                Ok(false)
            }
            StreamPiece::ParseError { span, detail } => {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.to_owned(),
                    member: Some(member.to_owned()),
                    span: Some(span),
                    reason: "malformed-record".to_owned(),
                    detail: Some(detail),
                });
                Ok(false)
            }
            StreamPiece::Record {
                span,
                inline_bytes,
                sha256,
                node,
            } => {
                // Handle Perplexity `{"conversations": [...]}` wrapper by
                // decomposing into separator + per-conversation objects so the
                // wrapper shard reconstructs byte-for-byte.
                if let Some(items) = node.get("conversations").and_then(JsonNode::as_array) {
                    if !items.is_empty() && items.iter().all(JsonNode::is_object) {
                        self.emit_wrapped_conversations(
                            span,
                            inline_bytes.as_deref(),
                            items,
                            container_id,
                            member,
                            forced_route,
                            span_source,
                        )?;
                        return Ok(true);
                    }
                }
                self.emit_single_json_record(
                    span,
                    inline_bytes.as_deref(),
                    &sha256,
                    &node,
                    container_id,
                    member,
                    forced_route,
                    span_source,
                )?;
                Ok(false)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_wrapped_conversations(
        &mut self,
        wrapper_span: ByteSpan,
        wrapper_inline: Option<&[u8]>,
        items: &[JsonNode],
        container_id: &str,
        member: &str,
        forced_route: Option<(&'static str, &'static str)>,
        span_source: &mut dyn SpanSource,
    ) -> Result<()> {
        if let Some(buf) = wrapper_inline {
            let mut cursor = wrapper_span.start;
            for item in items {
                let Some(rel_span) = item.raw_span() else {
                    continue;
                };
                let abs_start = wrapper_span.start + rel_span.start;
                let abs_end = wrapper_span.start + rel_span.end;
                if abs_start > cursor {
                    let sep_span = ByteSpan {
                        start: cursor,
                        end: abs_start,
                    };
                    let s = (sep_span.start - wrapper_span.start) as usize;
                    let e = (sep_span.end - wrapper_span.start) as usize;
                    self.emit_separator_slice(sep_span, &buf[s..e], container_id, member)?;
                }
                let abs_span = ByteSpan {
                    start: abs_start,
                    end: abs_end,
                };
                let s = (abs_start - wrapper_span.start) as usize;
                let e = (abs_end - wrapper_span.start) as usize;
                let slice = &buf[s..e];
                let sha256 = hex_sha256(&Sha256::digest(slice));
                let mut rebased = item.clone();
                rebase_node_spans(&mut rebased, rel_span.start);
                self.emit_single_json_record(
                    abs_span,
                    Some(slice),
                    &sha256,
                    &rebased,
                    container_id,
                    member,
                    forced_route,
                    span_source,
                )?;
                cursor = abs_end;
            }
            if wrapper_span.end > cursor {
                let tail_span = ByteSpan {
                    start: cursor,
                    end: wrapper_span.end,
                };
                let s = (tail_span.start - wrapper_span.start) as usize;
                let e = (tail_span.end - wrapper_span.start) as usize;
                self.emit_separator_slice(tail_span, &buf[s..e], container_id, member)?;
            }
            return Ok(());
        }

        let mut ordered_spans = Vec::with_capacity(items.len() * 2 + 1);
        let mut cursor = wrapper_span.start;
        let mut any_oversized = false;
        for item in items {
            let Some(rel_span) = item.raw_span() else {
                continue;
            };
            let abs_start = wrapper_span.start + rel_span.start;
            let abs_end = wrapper_span.start + rel_span.end;
            if abs_start > cursor {
                let sep_span = ByteSpan {
                    start: cursor,
                    end: abs_start,
                };
                if sep_span.end - sep_span.start > INLINE_RECORD_BUFFER_LIMIT as u64 {
                    any_oversized = true;
                }
                ordered_spans.push(sep_span);
            }
            let abs_span = ByteSpan {
                start: abs_start,
                end: abs_end,
            };
            if abs_span.end - abs_span.start > INLINE_RECORD_BUFFER_LIMIT as u64 {
                any_oversized = true;
            }
            ordered_spans.push(abs_span);
            cursor = abs_end;
        }
        if wrapper_span.end > cursor {
            let tail_span = ByteSpan {
                start: cursor,
                end: wrapper_span.end,
            };
            if tail_span.end - tail_span.start > INLINE_RECORD_BUFFER_LIMIT as u64 {
                any_oversized = true;
            }
            ordered_spans.push(tail_span);
        }

        if !any_oversized {
            // Every separator and conversation fits within INLINE_RECORD_BUFFER_LIMIT,
            // so a single sequential pass reads, hashes, and emits each span without rewinding.
            let mut cursor = wrapper_span.start;
            for item in items {
                let Some(rel_span) = item.raw_span() else {
                    continue;
                };
                let abs_start = wrapper_span.start + rel_span.start;
                let abs_end = wrapper_span.start + rel_span.end;
                if abs_start > cursor {
                    let sep_span = ByteSpan {
                        start: cursor,
                        end: abs_start,
                    };
                    let mut buf = Vec::with_capacity((sep_span.end - sep_span.start) as usize);
                    span_source.copy_span(sep_span, &mut buf)?;
                    self.emit_separator_slice(sep_span, &buf, container_id, member)?;
                }
                let abs_span = ByteSpan {
                    start: abs_start,
                    end: abs_end,
                };
                let mut buf = Vec::with_capacity((abs_span.end - abs_span.start) as usize);
                span_source.copy_span(abs_span, &mut buf)?;
                let sha256 = hex_sha256(&Sha256::digest(&buf));
                let mut rebased = item.clone();
                rebase_node_spans(&mut rebased, rel_span.start);
                self.emit_single_json_record(
                    abs_span,
                    Some(&buf),
                    &sha256,
                    &rebased,
                    container_id,
                    member,
                    forced_route,
                    span_source,
                )?;
                cursor = abs_end;
            }
            if wrapper_span.end > cursor {
                let tail_span = ByteSpan {
                    start: cursor,
                    end: wrapper_span.end,
                };
                let mut buf = Vec::with_capacity((tail_span.end - tail_span.start) as usize);
                span_source.copy_span(tail_span, &mut buf)?;
                self.emit_separator_slice(tail_span, &buf, container_id, member)?;
            }
            return Ok(());
        }

        // At least one span exceeds INLINE_RECORD_BUFFER_LIMIT: hash all spans in
        // one sequential pass, then stream each span in a second sequential pass.
        let digests = span_source.hash_spans_sequential(&ordered_spans)?;
        let mut digest_idx = 0usize;
        let mut cursor = wrapper_span.start;
        for item in items {
            let Some(rel_span) = item.raw_span() else {
                continue;
            };
            let abs_start = wrapper_span.start + rel_span.start;
            let abs_end = wrapper_span.start + rel_span.end;
            if abs_start > cursor {
                let sep_span = ByteSpan {
                    start: cursor,
                    end: abs_start,
                };
                let sha256 = &digests[digest_idx];
                digest_idx += 1;
                self.emit_separator_from_span(sep_span, sha256, container_id, member, span_source)?;
            }
            let abs_span = ByteSpan {
                start: abs_start,
                end: abs_end,
            };
            let sha256 = &digests[digest_idx];
            digest_idx += 1;
            let mut rebased = item.clone();
            rebase_node_spans(&mut rebased, rel_span.start);
            self.emit_single_json_record(
                abs_span,
                None,
                sha256,
                &rebased,
                container_id,
                member,
                forced_route,
                span_source,
            )?;
            cursor = abs_end;
        }
        if wrapper_span.end > cursor {
            let tail_span = ByteSpan {
                start: cursor,
                end: wrapper_span.end,
            };
            let sha256 = &digests[digest_idx];
            self.emit_separator_from_span(tail_span, sha256, container_id, member, span_source)?;
        }
        Ok(())
    }

    fn emit_separator_slice(
        &mut self,
        sep_span: ByteSpan,
        slice: &[u8],
        container_id: &str,
        member: &str,
    ) -> Result<()> {
        let object_id = self.alloc_object_id();
        let header = ObjectHeader {
            kind: "object".to_owned(),
            object_id,
            container_id: container_id.to_owned(),
            role: "shard-separator".to_owned(),
            member: Some(member.to_owned()),
            span: Some(sep_span),
            bytes: slice.len() as u64,
            sha256: hex_sha256(&Sha256::digest(slice)),
            asset_kind: None,
            media_type: None,
        };
        self.writer.write_object_slice(&header, slice)?;
        Ok(())
    }

    fn emit_separator_from_span(
        &mut self,
        sep_span: ByteSpan,
        sha256: &str,
        container_id: &str,
        member: &str,
        span_source: &mut dyn SpanSource,
    ) -> Result<()> {
        let object_id = self.alloc_object_id();
        let header = ObjectHeader {
            kind: "object".to_owned(),
            object_id,
            container_id: container_id.to_owned(),
            role: "shard-separator".to_owned(),
            member: Some(member.to_owned()),
            span: Some(sep_span),
            bytes: sep_span.end - sep_span.start,
            sha256: sha256.to_owned(),
            asset_kind: None,
            media_type: None,
        };
        write_span_object(span_source, sep_span, &header, &mut self.writer)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_single_json_record(
        &mut self,
        span: ByteSpan,
        inline_bytes: Option<&[u8]>,
        sha256: &str,
        node: &JsonNode,
        container_id: &str,
        member: &str,
        forced_route: Option<(&'static str, &'static str)>,
        span_source: &mut dyn SpanSource,
    ) -> Result<()> {
        let object_id = self.alloc_object_id();
        let header = ObjectHeader {
            kind: "object".to_owned(),
            object_id: object_id.clone(),
            container_id: container_id.to_owned(),
            role: "conversation-record".to_owned(),
            member: Some(member.to_owned()),
            span: Some(span),
            bytes: span.end - span.start,
            sha256: sha256.to_owned(),
            asset_kind: None,
            media_type: Some("application/json".to_owned()),
        };
        if let Some(bytes) = inline_bytes {
            self.writer.write_object_slice(&header, bytes)?;
        } else {
            write_span_object(span_source, span, &header, &mut self.writer)?;
        }

        let resolved = match self.options.format {
            InputFormat::Openai => Some(("openai-export", PROFILE_OPENAI_MAPPING_V1)),
            InputFormat::ChatgptExporter => Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1)),
            InputFormat::Perplexity => Some(("perplexity", PROFILE_PERPLEXITY_V1)),
            InputFormat::Cos => None,
            InputFormat::Auto => detect_json_record_route_with_hint(node, forced_route),
        };

        let Some((route, profile)) = resolved else {
            self.collection_gaps.push(CollectionGap {
                container_id: container_id.to_owned(),
                member: Some(member.to_owned()),
                span: Some(span),
                reason: "unsupported-record-shape".to_owned(),
                detail: Some("JSON record shape did not match a supported profile".to_owned()),
            });
            return Ok(());
        };

        let projected = match profile {
            PROFILE_OPENAI_MAPPING_V1 => {
                project_mapping_conversation(node, &object_id, route, profile, &mut self.project)
            }
            PROFILE_CHATGPT_EXPORTER_V1 => {
                project_chatgpt_exporter_flat_json(node, &object_id, &mut self.project)
            }
            PROFILE_PERPLEXITY_V1 => {
                project_perplexity_conversation(node, &object_id, &mut self.project)
            }
            _ => None,
        };

        if let Some(projected) = projected {
            self.emit_projected(projected)?;
        } else {
            self.collection_gaps.push(CollectionGap {
                container_id: container_id.to_owned(),
                member: Some(member.to_owned()),
                span: Some(span),
                reason: "missing-native-id".to_owned(),
                detail: Some(format!(
                    "record under {profile} lacked a native conversation id"
                )),
            });
        }
        Ok(())
    }

    fn ingest_directory(&mut self, root: &Path) -> Result<()> {
        // Check if this is a COS directory (explicit or auto-detected).
        if self.options.format == InputFormat::Cos
            || (self.options.format == InputFormat::Auto && looks_like_cos_directory(root)?)
        {
            return self.ingest_cos_directory(root);
        }

        let members = discover_dir_members(root)?;
        let container_id = self.alloc_container_id();

        let manifest_member = members
            .iter()
            .find(|m| m.name == "export_manifest.json")
            .cloned();

        let mut manifest_budget_hit: Option<(BudgetKind, u64)> = None;
        let manifest_selection = if let Some(ref m) = manifest_member {
            let mut file = crate::backend::open_regular_file(&m.path)?;
            match read_bounded_with_budgets(
                &mut file,
                Some(MAX_MANIFEST_BYTES),
                &mut self.scan_remaining,
                &mut self.decoded_remaining,
                usize::try_from(m.size).unwrap_or(0),
            )? {
                BoundedRead::Ok(bytes) => {
                    let val: Value = serde_json::from_slice(&bytes)
                        .context("parse export_manifest.json in directory")?;
                    Some(parse_manifest_selection(&val)?)
                }
                BoundedRead::HardLimitExceeded(_) => {
                    bail!(
                        "{} exceeds bounded read limit of {MAX_MANIFEST_BYTES} bytes",
                        m.path.display()
                    );
                }
                BoundedRead::BudgetExhausted { kind, bytes_read } => {
                    manifest_budget_hit = Some((kind, bytes_read));
                    None
                }
            }
        } else {
            None
        };

        let mut inventory = Vec::with_capacity(members.len());
        for m in &members {
            let (role, disposition_hint, mixed_conversations, reason) =
                classify_member(&m.name, manifest_selection.as_ref(), || {
                    read_file_prefix(&m.path, 32 * 1024).unwrap_or_default()
                });
            inventory.push(ContainerMember {
                name: m.name.clone(),
                bytes: m.size,
                compressed_bytes: None,
                crc32: None,
                role: role.to_owned(),
                disposition_hint: disposition_hint.to_owned(),
                mixed_conversations,
                reason,
            });
        }

        let container = ContainerEvent {
            kind: "container".to_owned(),
            container_id: container_id.clone(),
            supplied_name: root.display().to_string(),
            container_kind: "directory".to_owned(),
            bytes: None,
            sha256: None,
            members: inventory,
        };
        self.writer.write_json_line(&container)?;
        self.writer.counts.containers += 1;

        if let Some((kind, bytes_read)) = manifest_budget_hit {
            self.record_budget_gap(
                &container_id,
                Some("export_manifest.json".to_owned()),
                Some(ByteSpan {
                    start: 0,
                    end: bytes_read,
                }),
                kind,
            );
            return Ok(());
        }

        if let Some(selection) = manifest_selection {
            let mut associations = HashMap::new();
            for name in &selection.library_metadata_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(member) = members.iter().find(|m| m.name == *name) {
                    if let Ok(mut file) = crate::backend::open_regular_file(&member.path) {
                        match read_bounded_with_budgets(
                            &mut file,
                            Some(MAX_MANIFEST_BYTES),
                            &mut self.scan_remaining,
                            &mut self.decoded_remaining,
                            usize::try_from(member.size).unwrap_or(0),
                        )? {
                            BoundedRead::Ok(bytes) => {
                                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                    associations.extend(parse_library_assocs(&val));
                                }
                            }
                            BoundedRead::HardLimitExceeded(read_len) => {
                                self.collection_gaps.push(CollectionGap {
                                    container_id: container_id.clone(),
                                    member: Some(member.name.clone()),
                                    span: Some(ByteSpan {
                                        start: 0,
                                        end: read_len,
                                    }),
                                    reason: "record-bytes-bound".to_owned(),
                                    detail: Some(
                                        "library metadata member exceeds manifest size limit"
                                            .to_owned(),
                                    ),
                                });
                            }
                            BoundedRead::BudgetExhausted { kind, bytes_read } => {
                                self.record_budget_gap(
                                    &container_id,
                                    Some(member.name.clone()),
                                    Some(ByteSpan {
                                        start: 0,
                                        end: bytes_read,
                                    }),
                                    kind,
                                );
                                return Ok(());
                            }
                        }
                    }
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared library metadata member is missing".to_owned()),
                    });
                }
            }
            for name in &selection.conversation_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(member) = members.iter().find(|m| m.name == *name) {
                    self.ingest_json_file(
                        &member.path,
                        &container_id,
                        &member.name,
                        Some(("openai-export", PROFILE_OPENAI_MAPPING_V1)),
                        true,
                    )?;
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared conversation shard is missing".to_owned()),
                    });
                }
            }
            for name in &selection.library_content_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(member) = members.iter().find(|m| m.name == *name) {
                    let assoc = lookup_library_assoc(&associations, name);
                    self.ingest_directory_asset_member(member, &container_id, assoc.as_ref())?;
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared library asset member is missing".to_owned()),
                    });
                }
            }
        } else {
            let member_names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            let mapping_route_hint =
                mapping_route_from_format(detect_container_mapping_format(&member_names));
            let mut dat_members = Vec::new();
            let mut associations = HashMap::new();
            if let Some(lib) = members.iter().find(|m| m.name == "library_files.json") {
                if let Ok(mut file) = crate::backend::open_regular_file(&lib.path) {
                    match read_bounded_with_budgets(
                        &mut file,
                        Some(MAX_MANIFEST_BYTES),
                        &mut self.scan_remaining,
                        &mut self.decoded_remaining,
                        usize::try_from(lib.size).unwrap_or(0),
                    )? {
                        BoundedRead::Ok(bytes) => {
                            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                associations.extend(parse_library_assocs(&val));
                            }
                        }
                        BoundedRead::HardLimitExceeded(read_len) => {
                            self.collection_gaps.push(CollectionGap {
                                container_id: container_id.clone(),
                                member: Some(lib.name.clone()),
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: read_len,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: Some(
                                    "library_files.json exceeds manifest size limit".to_owned(),
                                ),
                            });
                        }
                        BoundedRead::BudgetExhausted { kind, bytes_read } => {
                            self.record_budget_gap(
                                &container_id,
                                Some(lib.name.clone()),
                                Some(ByteSpan {
                                    start: 0,
                                    end: bytes_read,
                                }),
                                kind,
                            );
                            return Ok(());
                        }
                    }
                }
            }
            for member in &members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if is_account_metadata_member(&member.name) {
                    continue;
                }
                if is_json_member(&member.name) {
                    self.ingest_json_file(
                        &member.path,
                        &container_id,
                        &member.name,
                        mapping_route_hint,
                        true,
                    )?;
                } else if member.name.ends_with(".dat") {
                    dat_members.push(member);
                } else if matches!(
                    self.options.format,
                    InputFormat::Auto | InputFormat::ChatgptExporter
                ) && (exporter::is_markdown_name(&member.name)
                    || exporter::is_html_name(&member.name))
                {
                    let is_html = exporter::is_html_name(&member.name);
                    if is_html {
                        let prefix = read_file_prefix(&member.path, 32 * 1024)?;
                        if is_mixed_account_html(&member.name, &prefix) {
                            continue;
                        }
                    }
                    self.ingest_exporter_document_file(
                        &member.path,
                        &container_id,
                        &member.name,
                        is_html,
                        true,
                    )?;
                }
            }
            for member in dat_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                let assoc = lookup_library_assoc(&associations, &member.name);
                self.ingest_directory_asset_member(member, &container_id, assoc.as_ref())?;
            }
        }
        Ok(())
    }

    fn ingest_directory_asset_member(
        &mut self,
        member: &DirMember,
        container_id: &str,
        assoc: Option<&LibraryFileAssoc>,
    ) -> Result<()> {
        let mut raw_file = crate::backend::open_regular_file(&member.path)
            .with_context(|| format!("open {}", member.path.display()))?;
        let (size, sha256, prefix) = match hash_and_sniff_bounded(
            &mut raw_file,
            &mut self.scan_remaining,
            &mut self.decoded_remaining,
            MEDIA_SNIFF_BYTES,
        )? {
            BoundedHash::Ok {
                bytes,
                sha256,
                prefix,
            } => (bytes, sha256, prefix),
            BoundedHash::BudgetExhausted { kind, bytes_read } => {
                self.record_budget_gap(
                    container_id,
                    Some(member.name.clone()),
                    Some(ByteSpan {
                        start: 0,
                        end: bytes_read,
                    }),
                    kind,
                );
                return Ok(());
            }
        };
        let (detected_kind, detected_media) = detect_media_from_bytes(&prefix);

        // Check if this `.dat` member is an OpenAI deep research report JSON.
        if detected_media == "application/json" && size <= MAX_REPORT_JSON_BYTES {
            let mut report_file = crate::backend::open_regular_file(&member.path)?;
            if let BoundedRead::Ok(bytes) = read_bounded_with_budgets(
                &mut report_file,
                Some(MAX_REPORT_JSON_BYTES),
                &mut None,
                &mut None,
                usize::try_from(size).unwrap_or(0),
            )? {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if val
                        .as_object()
                        .and_then(|o| o.get("widget_state"))
                        .is_some_and(Value::is_object)
                    {
                        let object_id = self.alloc_object_id();
                        let header = ObjectHeader {
                            kind: "object".to_owned(),
                            object_id: object_id.clone(),
                            container_id: container_id.to_owned(),
                            role: "report".to_owned(),
                            member: Some(member.name.clone()),
                            span: Some(ByteSpan {
                                start: 0,
                                end: size,
                            }),
                            bytes: size,
                            sha256: sha256.clone(),
                            asset_kind: Some("deep-research-report".to_owned()),
                            media_type: Some("application/json".to_owned()),
                        };
                        self.writer.write_object_slice(&header, &bytes)?;
                        self.member_digests.push(MemberDigest {
                            container_id: container_id.to_owned(),
                            member: member.name.clone(),
                            bytes: size,
                            sha256: sha256.clone(),
                            decomposed: false,
                            complete: true,
                        });
                        if let Some(asset) = build_deep_research_report_asset(
                            &val,
                            &member.name,
                            container_id,
                            &object_id,
                            &sha256,
                            size,
                            assoc,
                            &mut self.project,
                        ) {
                            self.writer.write_json_line(&asset)?;
                            self.writer.counts.assets += 1;
                        }
                        return Ok(());
                    }
                }
            }
        }

        let native_file_id = assoc.and_then(|a| a.file_id.clone()).or_else(|| {
            member
                .name
                .rsplit('/')
                .next()
                .and_then(|base| base.strip_suffix(".dat"))
                .map(str::to_owned)
        });
        let asset_kind = resolve_asset_kind(
            detected_kind,
            native_file_id.as_deref(),
            &self.project.file_kind_hints,
        );
        let object_id = self.alloc_object_id();
        let header = ObjectHeader {
            kind: "object".to_owned(),
            object_id: object_id.clone(),
            container_id: container_id.to_owned(),
            role: "asset-member".to_owned(),
            member: Some(member.name.clone()),
            span: Some(ByteSpan {
                start: 0,
                end: size,
            }),
            bytes: size,
            sha256: sha256.clone(),
            asset_kind: Some(asset_kind.clone()),
            media_type: Some(detected_media.to_owned()),
        };
        let mut file = crate::backend::open_regular_file(&member.path)?;
        self.writer.write_object_reader(&header, &mut file)?;
        self.member_digests.push(MemberDigest {
            container_id: container_id.to_owned(),
            member: member.name.clone(),
            bytes: size,
            sha256: sha256.clone(),
            decomposed: false,
            complete: true,
        });

        let conv_native_id =
            assoc.and_then(|a| a.backing.clone().or_else(|| a.originating.clone()));
        let conv_seq = conv_native_id
            .as_deref()
            .and_then(|id| self.project.conversation_seqs.get(id).copied());
        let basis = if conv_native_id.is_some() {
            "source-manifest"
        } else {
            "unassociated"
        };
        let asset = AssetEvent {
            kind: "asset".to_owned(),
            asset_id: self.project.alloc_asset_id(),
            identity: native_file_id.clone(),
            native_file_id,
            asset_kind,
            media_type: Some(detected_media.to_owned()),
            decoded_sha256: Some(sha256),
            decoded_bytes: Some(size),
            location: AssetLocation::Object {
                object_id,
                container_id: container_id.to_owned(),
                member: member.name.clone(),
            },
            association: AssetAssociation {
                conversation_seq: conv_seq,
                conversation_native_id: conv_native_id.clone(),
                node_id: assoc.and_then(|a| a.origin_message.clone()),
                part_index: None,
                basis: basis.to_owned(),
                containment: conv_native_id.is_some(),
            },
            metadata: None,
        };
        self.writer.write_json_line(&asset)?;
        self.writer.counts.assets += 1;
        Ok(())
    }

    fn ingest_cos_directory(&mut self, root: &Path) -> Result<()> {
        let session_dirs = discover_cos_sessions(root)?;
        let container_id = self.alloc_container_id();

        let mut all_members = Vec::new();
        for dir in &session_dirs {
            let meta_path = dir.join("meta.json");
            if let Ok(m) = fs::symlink_metadata(&meta_path) {
                if m.file_type().is_symlink() {
                    bail!("COS meta.json is a symlink: {}", meta_path.display());
                }
                if m.file_type().is_file() {
                    let rel = rel_member_name(root, &meta_path);
                    all_members.push(ContainerMember {
                        name: rel,
                        bytes: m.len(),
                        compressed_bytes: None,
                        crc32: None,
                        role: "cos-meta".to_owned(),
                        disposition_hint: "record".to_owned(),
                        mixed_conversations: false,
                        reason: None,
                    });
                }
            }
            let msg_dir = dir.join("messages");
            if let Ok(dm) = fs::symlink_metadata(&msg_dir) {
                if dm.file_type().is_symlink() || !dm.file_type().is_dir() {
                    bail!(
                        "COS messages path is not a directory: {}",
                        msg_dir.display()
                    );
                }
                let mut entries = Vec::new();
                for entry in fs::read_dir(&msg_dir)? {
                    let entry = entry?;
                    let ft = entry.file_type()?;
                    if ft.is_symlink() || !ft.is_file() {
                        bail!(
                            "COS messages contains non-regular member: {}",
                            entry.path().display()
                        );
                    }
                    if entry.path().extension().is_some_and(|e| e == "json") {
                        entries.push(entry.path());
                    }
                }
                entries.sort();
                for p in entries {
                    let m = fs::metadata(&p)?;
                    all_members.push(ContainerMember {
                        name: rel_member_name(root, &p),
                        bytes: m.len(),
                        compressed_bytes: None,
                        crc32: None,
                        role: "cos-message".to_owned(),
                        disposition_hint: "record".to_owned(),
                        mixed_conversations: false,
                        reason: None,
                    });
                }
            }
        }

        let container = ContainerEvent {
            kind: "container".to_owned(),
            container_id: container_id.clone(),
            supplied_name: root.display().to_string(),
            container_kind: "directory".to_owned(),
            bytes: None,
            sha256: None,
            members: all_members,
        };
        self.writer.write_json_line(&container)?;
        self.writer.counts.containers += 1;

        for dir in session_dirs {
            if self.is_budget_halted() {
                break;
            }
            let meta_path = dir.join("meta.json");
            let meta_member = rel_member_name(root, &meta_path);
            let meta_file = match crate::backend::open_regular_file(&meta_path) {
                Ok(f) => f,
                Err(err) => {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(meta_member),
                        span: None,
                        reason: "unreadable-cos-meta".to_owned(),
                        detail: Some(format!("{err:#}")),
                    });
                    continue;
                }
            };
            let meta_size = meta_file.metadata()?.len();
            if let Some(limit) = self.options.max_record_bytes {
                if meta_size > limit {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(meta_member),
                        span: Some(ByteSpan {
                            start: 0,
                            end: meta_size,
                        }),
                        reason: "record-bytes-bound".to_owned(),
                        detail: None,
                    });
                    continue;
                }
            }
            let (meta_node, meta_bytes_len, meta_sha) = match parse_single_json_bounded(
                meta_file,
                StreamLimits {
                    max_record_bytes: self.options.max_record_bytes,
                    scan_remaining: self.scan_remaining,
                    decoded_remaining: self.decoded_remaining,
                },
            ) {
                SingleJsonOutcome::Parsed(s) => {
                    self.scan_remaining = s.scan_remaining;
                    self.decoded_remaining = s.decoded_remaining;
                    (s.node, s.bytes, s.sha256)
                }
                SingleJsonOutcome::Oversized {
                    bytes,
                    scan_remaining,
                    decoded_remaining,
                } => {
                    self.scan_remaining = scan_remaining;
                    self.decoded_remaining = decoded_remaining;
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(meta_member),
                        span: Some(ByteSpan {
                            start: 0,
                            end: bytes,
                        }),
                        reason: "record-bytes-bound".to_owned(),
                        detail: None,
                    });
                    continue;
                }
                SingleJsonOutcome::BudgetExhausted {
                    bytes,
                    kind,
                    scan_remaining,
                    decoded_remaining,
                } => {
                    self.scan_remaining = scan_remaining;
                    self.decoded_remaining = decoded_remaining;
                    self.record_budget_gap(
                        &container_id,
                        Some(meta_member),
                        Some(ByteSpan {
                            start: 0,
                            end: bytes,
                        }),
                        kind,
                    );
                    break;
                }
                SingleJsonOutcome::Malformed {
                    detail,
                    scan_remaining,
                    decoded_remaining,
                    ..
                } => {
                    self.scan_remaining = scan_remaining;
                    self.decoded_remaining = decoded_remaining;
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(meta_member),
                        span: Some(ByteSpan {
                            start: 0,
                            end: meta_size,
                        }),
                        reason: "malformed-cos-meta".to_owned(),
                        detail: Some(detail),
                    });
                    continue;
                }
            };
            let meta_object_id = self.alloc_object_id();
            let meta_header = ObjectHeader {
                kind: "object".to_owned(),
                object_id: meta_object_id.clone(),
                container_id: container_id.clone(),
                role: "cos-meta".to_owned(),
                member: Some(meta_member.clone()),
                span: Some(ByteSpan {
                    start: 0,
                    end: meta_bytes_len,
                }),
                bytes: meta_bytes_len,
                sha256: meta_sha.clone(),
                asset_kind: None,
                media_type: Some("application/json".to_owned()),
            };
            let mut reopen_meta = crate::backend::open_regular_file(&meta_path)?;
            self.writer
                .write_object_reader(&meta_header, &mut reopen_meta)?;
            self.member_digests.push(MemberDigest {
                container_id: container_id.clone(),
                member: meta_member,
                bytes: meta_bytes_len,
                sha256: meta_sha,
                decomposed: false,
                complete: true,
            });

            let mut parsed_messages = Vec::new();
            let mut scoped_gaps = Vec::new();
            let msg_dir = dir.join("messages");
            if msg_dir.is_dir() {
                let mut files = Vec::new();
                for entry in fs::read_dir(&msg_dir)? {
                    let entry = entry?;
                    if entry.path().extension().is_some_and(|e| e == "json") {
                        files.push(entry.path());
                    }
                }
                files.sort();
                for msg_path in files {
                    if self.is_budget_halted() {
                        break;
                    }
                    let msg_member = rel_member_name(root, &msg_path);
                    let msg_file = match crate::backend::open_regular_file(&msg_path) {
                        Ok(f) => f,
                        Err(err) => {
                            scoped_gaps.push(ScopedGap {
                                object_id: None,
                                pointer: None,
                                span: None,
                                reason: "unreadable-cos-message".to_owned(),
                                detail: Some(format!("{msg_member}: {err:#}")),
                            });
                            continue;
                        }
                    };
                    let msg_size = msg_file.metadata()?.len();
                    if let Some(limit) = self.options.max_record_bytes {
                        if msg_size > limit {
                            scoped_gaps.push(ScopedGap {
                                object_id: None,
                                pointer: None,
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: msg_size,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: Some(msg_member),
                            });
                            continue;
                        }
                    }
                    let (msg_node, msg_len, msg_sha) = match parse_single_json_bounded(
                        msg_file,
                        StreamLimits {
                            max_record_bytes: self.options.max_record_bytes,
                            scan_remaining: self.scan_remaining,
                            decoded_remaining: self.decoded_remaining,
                        },
                    ) {
                        SingleJsonOutcome::Parsed(s) => {
                            self.scan_remaining = s.scan_remaining;
                            self.decoded_remaining = s.decoded_remaining;
                            (s.node, s.bytes, s.sha256)
                        }
                        SingleJsonOutcome::Oversized {
                            bytes,
                            scan_remaining,
                            decoded_remaining,
                        } => {
                            self.scan_remaining = scan_remaining;
                            self.decoded_remaining = decoded_remaining;
                            scoped_gaps.push(ScopedGap {
                                object_id: None,
                                pointer: None,
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: bytes,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: Some(msg_member),
                            });
                            continue;
                        }
                        SingleJsonOutcome::BudgetExhausted {
                            bytes,
                            kind,
                            scan_remaining,
                            decoded_remaining,
                        } => {
                            self.scan_remaining = scan_remaining;
                            self.decoded_remaining = decoded_remaining;
                            let span = Some(ByteSpan {
                                start: 0,
                                end: bytes,
                            });
                            scoped_gaps.push(ScopedGap {
                                object_id: None,
                                pointer: None,
                                span,
                                reason: kind.gap_reason().to_owned(),
                                detail: Some(format!("{msg_member}: {}", kind.detail())),
                            });
                            self.record_budget_gap(&container_id, Some(msg_member), span, kind);
                            break;
                        }
                        SingleJsonOutcome::Malformed {
                            detail,
                            scan_remaining,
                            decoded_remaining,
                            ..
                        } => {
                            self.scan_remaining = scan_remaining;
                            self.decoded_remaining = decoded_remaining;
                            scoped_gaps.push(ScopedGap {
                                object_id: None,
                                pointer: None,
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: msg_size,
                                }),
                                reason: "malformed-cos-message".to_owned(),
                                detail: Some(format!("{msg_member}: {detail}")),
                            });
                            continue;
                        }
                    };
                    let msg_obj_id = self.alloc_object_id();
                    let msg_header = ObjectHeader {
                        kind: "object".to_owned(),
                        object_id: msg_obj_id.clone(),
                        container_id: container_id.clone(),
                        role: "cos-message".to_owned(),
                        member: Some(msg_member.clone()),
                        span: Some(ByteSpan {
                            start: 0,
                            end: msg_len,
                        }),
                        bytes: msg_len,
                        sha256: msg_sha.clone(),
                        asset_kind: None,
                        media_type: Some("application/json".to_owned()),
                    };
                    let mut reopen_msg = crate::backend::open_regular_file(&msg_path)?;
                    self.writer
                        .write_object_reader(&msg_header, &mut reopen_msg)?;
                    self.member_digests.push(MemberDigest {
                        container_id: container_id.clone(),
                        member: msg_member.clone(),
                        bytes: msg_len,
                        sha256: msg_sha,
                        decomposed: false,
                        complete: true,
                    });
                    parsed_messages.push(CosParsedMessage {
                        member: msg_member,
                        object_id: msg_obj_id,
                        node: msg_node,
                    });
                }
            } else {
                scoped_gaps.push(ScopedGap {
                    object_id: Some(meta_object_id.clone()),
                    pointer: None,
                    span: None,
                    reason: "cos-messages-directory-missing".to_owned(),
                    detail: None,
                });
            }

            if let Some(projected) = project_cos_conversation(
                &meta_node,
                &meta_object_id,
                parsed_messages,
                scoped_gaps,
                &mut self.project,
            ) {
                self.emit_projected(projected)?;
            } else {
                self.collection_gaps.push(CollectionGap {
                    container_id: container_id.clone(),
                    member: Some(rel_member_name(root, &meta_path)),
                    span: None,
                    reason: "missing-native-id".to_owned(),
                    detail: Some("COS meta.json lacked a valid conversationId".to_owned()),
                });
            }
        }
        Ok(())
    }

    #[cfg(feature = "zip")]
    fn ingest_zip(&mut self, path: &Path) -> Result<()> {
        let container_id = self.alloc_container_id();
        // Hash the ZIP container exactly ONCE in a single streaming pass bounded by `--scan-bytes`.
        let mut raw_zip = crate::backend::open_regular_file(path)
            .with_context(|| format!("open ZIP archive {}", path.display()))?;
        let raw_len = raw_zip.metadata()?.len();
        let (zip_bytes, zip_sha256) =
            match hash_and_sniff_bounded(&mut raw_zip, &mut self.scan_remaining, &mut None, 0)? {
                BoundedHash::Ok { bytes, sha256, .. } => (bytes, sha256),
                BoundedHash::BudgetExhausted { kind, bytes_read } => {
                    let container = ContainerEvent {
                        kind: "container".to_owned(),
                        container_id: container_id.clone(),
                        supplied_name: path.display().to_string(),
                        container_kind: "zip".to_owned(),
                        bytes: Some(raw_len),
                        sha256: None,
                        members: Vec::new(),
                    };
                    self.writer.write_json_line(&container)?;
                    self.writer.counts.containers += 1;
                    self.record_budget_gap(
                        &container_id,
                        None,
                        Some(ByteSpan {
                            start: 0,
                            end: bytes_read,
                        }),
                        kind,
                    );
                    return Ok(());
                }
            };

        let file = crate::backend::open_regular_file(path)
            .with_context(|| format!("open ZIP archive {}", path.display()))?;
        let shared = SharedZipFile::new(file)
            .with_context(|| format!("inspect ZIP archive {}", path.display()))?;
        let mut archive = ZipArchive::new(shared).context("read ZIP central directory")?;

        let mut zip_members = Vec::new();
        let mut seen_names = HashSet::new();
        for idx in 0..archive.len() {
            let entry = archive.by_index(idx)?;
            let raw_name = entry.name().to_owned();
            let is_dir = entry.is_dir();
            if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
                bail!("supplied ZIP contains symlink member {raw_name}");
            }
            if is_dir {
                continue;
            }
            let norm = normalize_member_name(&raw_name)?;
            if !seen_names.insert(norm.clone()) {
                bail!("supplied ZIP contains duplicate member {norm}");
            }
            zip_members.push(ZipMemberInfo {
                index: idx,
                name: norm,
                size: entry.size(),
                compressed_size: entry.compressed_size(),
                crc32: entry.crc32(),
            });
        }
        zip_members.sort_by(|a, b| a.name.cmp(&b.name));

        let mut manifest_budget_hit: Option<(BudgetKind, u64)> = None;
        let manifest_selection = if let Some(m) = zip_members
            .iter()
            .find(|m| m.name == "export_manifest.json")
        {
            let mut entry = archive.by_index(m.index)?;
            match read_bounded_with_budgets(
                &mut entry,
                Some(MAX_MANIFEST_BYTES),
                &mut None,
                &mut self.decoded_remaining,
                usize::try_from(m.size).unwrap_or(0),
            )? {
                BoundedRead::Ok(bytes) => {
                    let val: Value = serde_json::from_slice(&bytes)
                        .context("parse export_manifest.json in ZIP")?;
                    Some(parse_manifest_selection(&val)?)
                }
                BoundedRead::HardLimitExceeded(_) => {
                    bail!("export_manifest.json exceeds manifest size limit");
                }
                BoundedRead::BudgetExhausted { kind, bytes_read } => {
                    manifest_budget_hit = Some((kind, bytes_read));
                    None
                }
            }
        } else {
            None
        };

        let mut inventory = Vec::with_capacity(zip_members.len());
        let prefix_cap = self
            .decoded_remaining
            .map_or(32 * 1024, |rem| rem.min(32 * 1024) as usize);
        for m in &zip_members {
            let (role, disposition_hint, mixed_conversations, reason) =
                classify_member(&m.name, manifest_selection.as_ref(), || {
                    read_zip_prefix(&mut archive, m.index, prefix_cap).unwrap_or_default()
                });
            inventory.push(ContainerMember {
                name: m.name.clone(),
                bytes: m.size,
                compressed_bytes: Some(m.compressed_size),
                crc32: Some(m.crc32),
                role: role.to_owned(),
                disposition_hint: disposition_hint.to_owned(),
                mixed_conversations,
                reason,
            });
        }

        let container = ContainerEvent {
            kind: "container".to_owned(),
            container_id: container_id.clone(),
            supplied_name: path.display().to_string(),
            container_kind: "zip".to_owned(),
            bytes: Some(zip_bytes),
            sha256: Some(zip_sha256),
            members: inventory,
        };
        self.writer.write_json_line(&container)?;
        self.writer.counts.containers += 1;

        if let Some((kind, bytes_read)) = manifest_budget_hit {
            self.record_budget_gap(
                &container_id,
                Some("export_manifest.json".to_owned()),
                Some(ByteSpan {
                    start: 0,
                    end: bytes_read,
                }),
                kind,
            );
            return Ok(());
        }

        if let Some(selection) = manifest_selection {
            let mut associations = HashMap::new();
            for name in &selection.library_metadata_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(m) = zip_members.iter().find(|m| m.name == *name) {
                    if let Ok(mut entry) = archive.by_index(m.index) {
                        match read_bounded_with_budgets(
                            &mut entry,
                            Some(MAX_MANIFEST_BYTES),
                            &mut None,
                            &mut self.decoded_remaining,
                            usize::try_from(m.size).unwrap_or(0),
                        )? {
                            BoundedRead::Ok(bytes) => {
                                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                    associations.extend(parse_library_assocs(&val));
                                }
                            }
                            BoundedRead::HardLimitExceeded(read_len) => {
                                self.collection_gaps.push(CollectionGap {
                                    container_id: container_id.clone(),
                                    member: Some(m.name.clone()),
                                    span: Some(ByteSpan {
                                        start: 0,
                                        end: read_len,
                                    }),
                                    reason: "record-bytes-bound".to_owned(),
                                    detail: Some(
                                        "library metadata member exceeds manifest size limit"
                                            .to_owned(),
                                    ),
                                });
                            }
                            BoundedRead::BudgetExhausted { kind, bytes_read } => {
                                self.record_budget_gap(
                                    &container_id,
                                    Some(m.name.clone()),
                                    Some(ByteSpan {
                                        start: 0,
                                        end: bytes_read,
                                    }),
                                    kind,
                                );
                                return Ok(());
                            }
                        }
                    }
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared library metadata member is missing".to_owned()),
                    });
                }
            }
            for name in &selection.conversation_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(m) = zip_members.iter().find(|m| m.name == *name) {
                    self.ingest_zip_json_member(
                        &mut archive,
                        m,
                        &container_id,
                        Some(("openai-export", PROFILE_OPENAI_MAPPING_V1)),
                    )?;
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared conversation shard is missing".to_owned()),
                    });
                }
            }
            for name in &selection.library_content_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if let Some(m) = zip_members.iter().find(|m| m.name == *name) {
                    let assoc = lookup_library_assoc(&associations, name);
                    self.ingest_zip_asset_member(&mut archive, m, &container_id, assoc.as_ref())?;
                } else {
                    self.collection_gaps.push(CollectionGap {
                        container_id: container_id.clone(),
                        member: Some(name.clone()),
                        span: None,
                        reason: "manifest-member-missing".to_owned(),
                        detail: Some("declared library asset member is missing".to_owned()),
                    });
                }
            }
        } else {
            let member_names: Vec<&str> = zip_members.iter().map(|m| m.name.as_str()).collect();
            let mapping_route_hint =
                mapping_route_from_format(detect_container_mapping_format(&member_names));
            let mut associations = HashMap::new();
            if let Some(lib) = zip_members.iter().find(|m| m.name == "library_files.json") {
                if let Ok(mut entry) = archive.by_index(lib.index) {
                    match read_bounded_with_budgets(
                        &mut entry,
                        Some(MAX_MANIFEST_BYTES),
                        &mut None,
                        &mut self.decoded_remaining,
                        usize::try_from(lib.size).unwrap_or(0),
                    )? {
                        BoundedRead::Ok(bytes) => {
                            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                associations.extend(parse_library_assocs(&val));
                            }
                        }
                        BoundedRead::HardLimitExceeded(read_len) => {
                            self.collection_gaps.push(CollectionGap {
                                container_id: container_id.clone(),
                                member: Some(lib.name.clone()),
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: read_len,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: Some(
                                    "library_files.json exceeds manifest size limit".to_owned(),
                                ),
                            });
                        }
                        BoundedRead::BudgetExhausted { kind, bytes_read } => {
                            self.record_budget_gap(
                                &container_id,
                                Some(lib.name.clone()),
                                Some(ByteSpan {
                                    start: 0,
                                    end: bytes_read,
                                }),
                                kind,
                            );
                            return Ok(());
                        }
                    }
                }
            }
            let mut dat_members = Vec::new();
            for m in &zip_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                if is_account_metadata_member(&m.name) {
                    continue;
                }
                if is_json_member(&m.name) {
                    self.ingest_zip_json_member(
                        &mut archive,
                        m,
                        &container_id,
                        mapping_route_hint,
                    )?;
                } else if m.name.ends_with(".dat") {
                    dat_members.push(m);
                } else if matches!(
                    self.options.format,
                    InputFormat::Auto | InputFormat::ChatgptExporter
                ) && (exporter::is_markdown_name(&m.name)
                    || exporter::is_html_name(&m.name))
                {
                    let is_html = exporter::is_html_name(&m.name);
                    if is_html {
                        let html_prefix_cap = self
                            .decoded_remaining
                            .map_or(32 * 1024, |rem| rem.min(32 * 1024) as usize);
                        let prefix = read_zip_prefix(&mut archive, m.index, html_prefix_cap)?;
                        if is_mixed_account_html(&m.name, &prefix) {
                            continue;
                        }
                    }
                    if let Some(limit) = self.options.max_record_bytes {
                        if m.size > limit {
                            self.collection_gaps.push(CollectionGap {
                                container_id: container_id.clone(),
                                member: Some(m.name.clone()),
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: m.size,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: None,
                            });
                            continue;
                        }
                    }
                    let hard_limit = self
                        .options
                        .max_record_bytes
                        .unwrap_or(MAX_EXPORTER_DOCUMENT_BYTES)
                        .min(MAX_EXPORTER_DOCUMENT_BYTES);
                    let mut entry = archive.by_index(m.index)?;
                    match read_bounded_with_budgets(
                        &mut entry,
                        Some(hard_limit),
                        &mut None,
                        &mut self.decoded_remaining,
                        usize::try_from(m.size).unwrap_or(0),
                    )? {
                        BoundedRead::Ok(bytes) => {
                            self.ingest_exporter_document_bytes(
                                &bytes,
                                &container_id,
                                &m.name,
                                is_html,
                            )?;
                        }
                        BoundedRead::HardLimitExceeded(read_len) => {
                            self.collection_gaps.push(CollectionGap {
                                container_id: container_id.clone(),
                                member: Some(m.name.clone()),
                                span: Some(ByteSpan {
                                    start: 0,
                                    end: read_len,
                                }),
                                reason: "record-bytes-bound".to_owned(),
                                detail: Some(format!("{} exceeds record size limit", m.name)),
                            });
                        }
                        BoundedRead::BudgetExhausted { kind, bytes_read } => {
                            self.record_budget_gap(
                                &container_id,
                                Some(m.name.clone()),
                                Some(ByteSpan {
                                    start: 0,
                                    end: bytes_read,
                                }),
                                kind,
                            );
                            return Ok(());
                        }
                    }
                }
            }
            for m in dat_members {
                if self.is_budget_halted() {
                    return Ok(());
                }
                let assoc = lookup_library_assoc(&associations, &m.name);
                self.ingest_zip_asset_member(&mut archive, m, &container_id, assoc.as_ref())?;
            }
        }
        Ok(())
    }

    #[cfg(feature = "zip")]
    fn ingest_zip_json_member(
        &mut self,
        archive: &mut ZipArchive<SharedZipFile>,
        member: &ZipMemberInfo,
        container_id: &str,
        forced_route: Option<(&'static str, &'static str)>,
    ) -> Result<()> {
        let mut span_archive = archive.clone();
        let fallback_archive = archive.clone();
        let entry = archive.by_index(member.index)?;
        let limits = StreamLimits {
            max_record_bytes: self.options.max_record_bytes,
            scan_remaining: None,
            decoded_remaining: self.decoded_remaining,
        };
        let mut span_source = ZipSpanSource::new(&mut span_archive, fallback_archive, member.index);
        let container_id_owned = container_id.to_owned();
        let member_name = member.name.clone();
        let mut wrapped_decomposed = false;

        let (summary, remaining) = stream_json_member(entry, limits, |piece| {
            let did_decompose = self.handle_json_piece(
                piece,
                &container_id_owned,
                &member_name,
                forced_route,
                &mut span_source,
            )?;
            wrapped_decomposed |= did_decompose;
            Ok(())
        })?;
        self.decoded_remaining = remaining;
        if let Some(kind) = summary.budget_exhausted {
            self.budget_halted = Some(kind);
        }
        self.member_digests.push(MemberDigest {
            container_id: container_id.to_owned(),
            member: member.name.clone(),
            bytes: summary.bytes,
            sha256: summary.sha256,
            decomposed: summary.decomposed || wrapped_decomposed,
            complete: summary.complete,
        });
        Ok(())
    }

    #[cfg(feature = "zip")]
    fn ingest_zip_asset_member(
        &mut self,
        archive: &mut ZipArchive<SharedZipFile>,
        member: &ZipMemberInfo,
        container_id: &str,
        assoc: Option<&LibraryFileAssoc>,
    ) -> Result<()> {
        // Compute exact SHA-256 and sniff media prefix in one bounded streaming pass.
        let (size, sha256, prefix) = {
            let mut entry = archive.by_index(member.index)?;
            match hash_and_sniff_bounded(
                &mut entry,
                &mut None,
                &mut self.decoded_remaining,
                MEDIA_SNIFF_BYTES,
            )? {
                BoundedHash::Ok {
                    bytes,
                    sha256,
                    prefix,
                } => (bytes, sha256, prefix),
                BoundedHash::BudgetExhausted { kind, bytes_read } => {
                    self.record_budget_gap(
                        container_id,
                        Some(member.name.clone()),
                        Some(ByteSpan {
                            start: 0,
                            end: bytes_read,
                        }),
                        kind,
                    );
                    return Ok(());
                }
            }
        };
        let (detected_kind, detected_media) = detect_media_from_bytes(&prefix);

        if detected_media == "application/json" && size <= MAX_REPORT_JSON_BYTES {
            let mut entry = archive.by_index(member.index)?;
            if let BoundedRead::Ok(bytes) = read_bounded_with_budgets(
                &mut entry,
                Some(MAX_REPORT_JSON_BYTES),
                &mut None,
                &mut None,
                usize::try_from(size).unwrap_or(0),
            )? {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if val
                        .as_object()
                        .and_then(|o| o.get("widget_state"))
                        .is_some_and(Value::is_object)
                    {
                        let object_id = self.alloc_object_id();
                        let header = ObjectHeader {
                            kind: "object".to_owned(),
                            object_id: object_id.clone(),
                            container_id: container_id.to_owned(),
                            role: "report".to_owned(),
                            member: Some(member.name.clone()),
                            span: Some(ByteSpan {
                                start: 0,
                                end: size,
                            }),
                            bytes: size,
                            sha256: sha256.clone(),
                            asset_kind: Some("deep-research-report".to_owned()),
                            media_type: Some("application/json".to_owned()),
                        };
                        self.writer.write_object_slice(&header, &bytes)?;
                        self.member_digests.push(MemberDigest {
                            container_id: container_id.to_owned(),
                            member: member.name.clone(),
                            bytes: size,
                            sha256: sha256.clone(),
                            decomposed: false,
                            complete: true,
                        });
                        if let Some(asset) = build_deep_research_report_asset(
                            &val,
                            &member.name,
                            container_id,
                            &object_id,
                            &sha256,
                            size,
                            assoc,
                            &mut self.project,
                        ) {
                            self.writer.write_json_line(&asset)?;
                            self.writer.counts.assets += 1;
                        }
                        return Ok(());
                    }
                }
            }
        }

        let native_file_id = assoc.and_then(|a| a.file_id.clone()).or_else(|| {
            member
                .name
                .rsplit('/')
                .next()
                .and_then(|base| base.strip_suffix(".dat"))
                .map(str::to_owned)
        });
        let asset_kind = resolve_asset_kind(
            detected_kind,
            native_file_id.as_deref(),
            &self.project.file_kind_hints,
        );
        let object_id = self.alloc_object_id();
        let header = ObjectHeader {
            kind: "object".to_owned(),
            object_id: object_id.clone(),
            container_id: container_id.to_owned(),
            role: "asset-member".to_owned(),
            member: Some(member.name.clone()),
            span: Some(ByteSpan {
                start: 0,
                end: size,
            }),
            bytes: size,
            sha256: sha256.clone(),
            asset_kind: Some(asset_kind.clone()),
            media_type: Some(detected_media.to_owned()),
        };
        let mut entry = archive.by_index(member.index)?;
        self.writer.write_object_reader(&header, &mut entry)?;
        self.member_digests.push(MemberDigest {
            container_id: container_id.to_owned(),
            member: member.name.clone(),
            bytes: size,
            sha256: sha256.clone(),
            decomposed: false,
            complete: true,
        });

        let conv_native_id =
            assoc.and_then(|a| a.backing.clone().or_else(|| a.originating.clone()));
        let conv_seq = conv_native_id
            .as_deref()
            .and_then(|id| self.project.conversation_seqs.get(id).copied());
        let basis = if conv_native_id.is_some() {
            "source-manifest"
        } else {
            "unassociated"
        };
        let asset = AssetEvent {
            kind: "asset".to_owned(),
            asset_id: self.project.alloc_asset_id(),
            identity: native_file_id.clone(),
            native_file_id,
            asset_kind,
            media_type: Some(detected_media.to_owned()),
            decoded_sha256: Some(sha256),
            decoded_bytes: Some(size),
            location: AssetLocation::Object {
                object_id,
                container_id: container_id.to_owned(),
                member: member.name.clone(),
            },
            association: AssetAssociation {
                conversation_seq: conv_seq,
                conversation_native_id: conv_native_id.clone(),
                node_id: assoc.and_then(|a| a.origin_message.clone()),
                part_index: None,
                basis: basis.to_owned(),
                containment: conv_native_id.is_some(),
            },
            metadata: None,
        };
        self.writer.write_json_line(&asset)?;
        self.writer.counts.assets += 1;
        Ok(())
    }
}

trait SpanSource {
    fn copy_span(&mut self, span: ByteSpan, dst: &mut dyn Write) -> Result<()>;

    fn hash_span(&mut self, span: ByteSpan) -> Result<String> {
        let mut sink = HashWriter {
            hasher: Sha256::new(),
        };
        self.copy_span(span, &mut sink)?;
        Ok(hex_sha256(&sink.hasher.finalize()))
    }

    fn hash_spans_sequential(&mut self, spans: &[ByteSpan]) -> Result<Vec<String>> {
        spans.iter().map(|&span| self.hash_span(span)).collect()
    }
}

fn write_span_object<W: Write>(
    source: &mut dyn SpanSource,
    span: ByteSpan,
    header: &ObjectHeader,
    writer: &mut StreamWriter<W>,
) -> Result<()> {
    writer.write_object_with(header, |dst| source.copy_span(span, dst))
}

struct HashWriter {
    hasher: Sha256,
}

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FileSpanSource {
    path: PathBuf,
    file: Option<File>,
}

impl SpanSource for FileSpanSource {
    fn copy_span(&mut self, span: ByteSpan, dst: &mut dyn Write) -> Result<()> {
        if self.file.is_none() {
            self.file = Some(crate::backend::open_regular_file(&self.path)?);
        }
        let file = self.file.as_mut().expect("opened file span source");
        file.seek(SeekFrom::Start(span.start))?;
        let mut limited = file.take(span.end - span.start);
        copy_chunks(&mut limited, dst)?;
        Ok(())
    }
}

#[cfg(feature = "zip")]
struct SharedZipFileInner {
    file: File,
    actual_pos: u64,
}

/// Cloneable `Read + Seek` handle over a single open ZIP file so `ZipArchive`
/// clones share the parsed central directory without reopening or re-parsing.
#[cfg(feature = "zip")]
#[derive(Clone)]
struct SharedZipFile {
    inner: Arc<Mutex<SharedZipFileInner>>,
    pos: u64,
    len: u64,
}

#[cfg(feature = "zip")]
impl SharedZipFile {
    fn new(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(Mutex::new(SharedZipFileInner {
                file,
                actual_pos: 0,
            })),
            pos: 0,
            len,
        })
    }
}

#[cfg(feature = "zip")]
impl Read for SharedZipFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("ZIP file lock poisoned"))?;
        if guard.actual_pos != self.pos {
            guard.file.seek(SeekFrom::Start(self.pos))?;
            guard.actual_pos = self.pos;
        }
        match guard.file.read(buf) {
            Ok(n) => {
                self.pos = self.pos.saturating_add(n as u64);
                guard.actual_pos = self.pos;
                Ok(n)
            }
            Err(err) => {
                guard.actual_pos = u64::MAX;
                Err(err)
            }
        }
    }
}

#[cfg(feature = "zip")]
impl Seek for SharedZipFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = u64::try_from(target).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid seek past u64::MAX")
        })?;
        Ok(self.pos)
    }
}

#[cfg(feature = "zip")]
enum ZipCursor<'a> {
    Closed,
    Unopened(&'a mut ZipArchive<SharedZipFile>),
    Open {
        entry: Box<zip::read::ZipFile<'a>>,
        pos: u64,
    },
}

#[cfg(feature = "zip")]
struct ZipSpanSource<'a> {
    cursor: ZipCursor<'a>,
    fallback_archive: ZipArchive<SharedZipFile>,
    member_index: usize,
    #[cfg(test)]
    rewinds: usize,
}

#[cfg(feature = "zip")]
impl<'a> ZipSpanSource<'a> {
    fn new(
        cursor_archive: &'a mut ZipArchive<SharedZipFile>,
        fallback_archive: ZipArchive<SharedZipFile>,
        member_index: usize,
    ) -> Self {
        Self {
            cursor: ZipCursor::Unopened(cursor_archive),
            fallback_archive,
            member_index,
            #[cfg(test)]
            rewinds: 0,
        }
    }
}

#[cfg(feature = "zip")]
impl SpanSource for ZipSpanSource<'_> {
    fn copy_span(&mut self, span: ByteSpan, dst: &mut dyn Write) -> Result<()> {
        if matches!(self.cursor, ZipCursor::Unopened(_)) {
            if let ZipCursor::Unopened(archive) =
                std::mem::replace(&mut self.cursor, ZipCursor::Closed)
            {
                let entry = ZipArchive::by_index(archive, self.member_index)?;
                self.cursor = ZipCursor::Open {
                    entry: Box::new(entry),
                    pos: 0,
                };
            }
        }
        if let ZipCursor::Open { entry, pos } = &mut self.cursor {
            if span.start >= *pos {
                let delta = span.start - *pos;
                if delta > 0 {
                    skip_exact(entry.as_mut(), delta)?;
                }
                let mut limited = entry.as_mut().take(span.end - span.start);
                copy_chunks(&mut limited, dst)?;
                *pos = span.end;
                return Ok(());
            }
        }
        #[cfg(test)]
        {
            self.rewinds += 1;
        }
        let mut entry = self.fallback_archive.by_index(self.member_index)?;
        skip_exact(&mut entry, span.start)?;
        let mut limited = entry.take(span.end - span.start);
        copy_chunks(&mut limited, dst)?;
        Ok(())
    }

    fn hash_spans_sequential(&mut self, spans: &[ByteSpan]) -> Result<Vec<String>> {
        let monotonic = spans.windows(2).all(|w| w[1].start >= w[0].end);
        if !monotonic {
            return spans.iter().map(|&span| self.hash_span(span)).collect();
        }
        let mut entry = self.fallback_archive.by_index(self.member_index)?;
        let mut pos = 0u64;
        let mut out = Vec::with_capacity(spans.len());
        for &span in spans {
            if span.start > pos {
                skip_exact(&mut entry, span.start - pos)?;
            }
            let mut sink = HashWriter {
                hasher: Sha256::new(),
            };
            let mut limited = (&mut entry).take(span.end - span.start);
            copy_chunks(&mut limited, &mut sink)?;
            pos = span.end;
            out.push(hex_sha256(&sink.hasher.finalize()));
        }
        Ok(out)
    }
}

fn copy_chunks<R: Read>(reader: &mut R, dst: &mut dyn Write) -> io::Result<u64> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok(total)
}

#[derive(Clone, Debug)]
struct DirMember {
    name: String,
    path: PathBuf,
    size: u64,
}

#[cfg(feature = "zip")]
#[derive(Clone, Debug)]
struct ZipMemberInfo {
    index: usize,
    name: String,
    size: u64,
    compressed_size: u64,
    crc32: u32,
}

#[derive(Clone, Debug, Default)]
struct ManifestSelection {
    conversation_members: Vec<String>,
    library_metadata_members: Vec<String>,
    library_content_members: Vec<String>,
}

fn format_name(format: InputFormat) -> &'static str {
    match format {
        InputFormat::Auto => "auto",
        InputFormat::Openai => "openai",
        InputFormat::ChatgptExporter => "chatgpt-exporter",
        InputFormat::Cos => "cos",
        InputFormat::Perplexity => "perplexity",
    }
}

fn mapping_route_from_format(format: Option<InputFormat>) -> Option<(&'static str, &'static str)> {
    match format {
        Some(InputFormat::Openai) => Some(("openai-export", PROFILE_OPENAI_MAPPING_V1)),
        Some(InputFormat::ChatgptExporter) => {
            Some(("chatgpt-exporter", PROFILE_CHATGPT_EXPORTER_V1))
        }
        _ => None,
    }
}

enum BoundedRead {
    Ok(Vec<u8>),
    HardLimitExceeded(u64),
    BudgetExhausted { kind: BudgetKind, bytes_read: u64 },
}

fn read_bounded_with_budgets<R: Read>(
    reader: &mut R,
    hard_limit: Option<u64>,
    scan_remaining: &mut Option<u64>,
    decoded_remaining: &mut Option<u64>,
    hint_capacity: usize,
) -> Result<BoundedRead> {
    let old_scan = *scan_remaining;
    let old_decoded = *decoded_remaining;
    let mut limit = hard_limit.unwrap_or(u64::MAX);
    if let Some(rem) = old_scan {
        limit = limit.min(rem);
    }
    if let Some(rem) = old_decoded {
        limit = limit.min(rem);
    }
    let cap = usize::try_from(limit)
        .unwrap_or(MAX_INITIAL_READ_CAPACITY)
        .min(hint_capacity)
        .min(MAX_INITIAL_READ_CAPACITY);
    let mut bytes = Vec::with_capacity(cap);
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let read_len = bytes.len() as u64;
    if let Some(rem) = scan_remaining {
        *rem = rem.saturating_sub(read_len);
    }
    if let Some(rem) = decoded_remaining {
        *rem = rem.saturating_sub(read_len);
    }
    if limit < u64::MAX && read_len > limit {
        if let Some(rem) = old_scan {
            if read_len > rem {
                return Ok(BoundedRead::BudgetExhausted {
                    kind: BudgetKind::Scan,
                    bytes_read: rem,
                });
            }
        }
        if let Some(rem) = old_decoded {
            if read_len > rem {
                return Ok(BoundedRead::BudgetExhausted {
                    kind: BudgetKind::Decoded,
                    bytes_read: rem,
                });
            }
        }
        return Ok(BoundedRead::HardLimitExceeded(read_len));
    }
    Ok(BoundedRead::Ok(bytes))
}

enum BoundedHash {
    Ok {
        bytes: u64,
        sha256: String,
        prefix: Vec<u8>,
    },
    BudgetExhausted {
        kind: BudgetKind,
        bytes_read: u64,
    },
}

fn hash_and_sniff_bounded<R: Read>(
    reader: &mut R,
    scan_remaining: &mut Option<u64>,
    decoded_remaining: &mut Option<u64>,
    sniff_limit: usize,
) -> Result<BoundedHash> {
    let mut hasher = Sha256::new();
    let mut prefix = Vec::with_capacity(sniff_limit.min(32 * 1024));
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let exhausted = if *scan_remaining == Some(0) {
            Some(BudgetKind::Scan)
        } else if *decoded_remaining == Some(0) {
            Some(BudgetKind::Decoded)
        } else {
            None
        };
        if let Some(kind) = exhausted {
            let mut probe = [0u8; 1];
            let n = reader.read(&mut probe)?;
            if n == 0 {
                return Ok(BoundedHash::Ok {
                    bytes: total,
                    sha256: hex_sha256(&hasher.finalize()),
                    prefix,
                });
            }
            return Ok(BoundedHash::BudgetExhausted {
                kind,
                bytes_read: total,
            });
        }
        let mut max_read = buf.len();
        if let Some(rem) = *scan_remaining {
            max_read = max_read.min(rem.min(usize::MAX as u64) as usize);
        }
        if let Some(rem) = *decoded_remaining {
            max_read = max_read.min(rem.min(usize::MAX as u64) as usize);
        }
        let n = reader.read(&mut buf[..max_read])?;
        if n == 0 {
            return Ok(BoundedHash::Ok {
                bytes: total,
                sha256: hex_sha256(&hasher.finalize()),
                prefix,
            });
        }
        hasher.update(&buf[..n]);
        if prefix.len() < sniff_limit {
            let take = (sniff_limit - prefix.len()).min(n);
            prefix.extend_from_slice(&buf[..take]);
        }
        total += n as u64;
        if let Some(rem) = scan_remaining {
            *rem = rem.saturating_sub(n as u64);
        }
        if let Some(rem) = decoded_remaining {
            *rem = rem.saturating_sub(n as u64);
        }
    }
}

#[cfg(feature = "zip")]
fn skip_exact<R: Read>(reader: &mut R, mut to_skip: u64) -> io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    while to_skip > 0 {
        let want = to_skip.min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "ZIP member ended before requested span",
            ));
        }
        to_skip -= n as u64;
    }
    Ok(())
}

#[cfg(feature = "zip")]
fn is_zip_file(path: &Path) -> Result<bool> {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        return Ok(true);
    }
    let mut file = crate::backend::open_regular_file(path)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    Ok(n == 4 && (magic == *b"PK\x03\x04" || magic == *b"PK\x05\x06" || magic == *b"PK\x07\x08"))
}

fn read_file_prefix(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = crate::backend::open_regular_file(path)?;
    let mut buf = Vec::with_capacity(limit.min(32 * 1024));
    file.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(feature = "zip")]
fn read_zip_prefix<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut entry = archive.by_index(index)?;
    let mut buf = Vec::with_capacity(limit.min(32 * 1024));
    (&mut entry).take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn resolve_asset_kind(
    detected_kind: &str,
    native_file_id: Option<&str>,
    hints: &HashMap<String, String>,
) -> String {
    if detected_kind == "audio" {
        return "audio".to_owned();
    }
    if let Some(fid) = native_file_id {
        if let Some(hint) = hints.get(fid) {
            if hint == "audio" || detected_kind == "binary" {
                return hint.clone();
            }
        }
    }
    detected_kind.to_owned()
}

fn is_json_member(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("jsonl"))
}

fn is_account_metadata_member(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    matches!(
        base,
        "export_manifest.json"
            | "library_files.json"
            | "user.json"
            | "group_chats.json"
            | "conversation_summaries.json"
            | "message_feedback.json"
            | "shared_conversations.json"
            | "model_comparisons.json"
    )
}

fn is_mixed_account_html(name: &str, prefix: &[u8]) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.eq_ignore_ascii_case("chat.html") {
        return true;
    }
    if !exporter::is_html_name(name) {
        return false;
    }
    let text = String::from_utf8_lossy(prefix);
    let is_exporter = text.contains("conversation-item")
        && (text.contains("conversation-content") || text.contains("pionxzh/chatgpt-exporter"));
    if is_exporter {
        return false;
    }
    text.contains("var jsonData") || text.contains("assetsJson")
}

fn classify_member<F>(
    name: &str,
    manifest: Option<&ManifestSelection>,
    read_prefix: F,
) -> (&'static str, &'static str, bool, Option<String>)
where
    F: FnOnce() -> Vec<u8>,
{
    if name == "export_manifest.json" {
        return ("manifest", "metadata", false, None);
    }
    if name == "library_files.json"
        || manifest.is_some_and(|m| m.library_metadata_members.iter().any(|x| x == name))
    {
        return ("library-metadata", "metadata", false, None);
    }
    if manifest.is_some_and(|m| m.conversation_members.iter().any(|x| x == name)) {
        return ("conversation-shard", "decomposed", false, None);
    }
    if manifest.is_some_and(|m| m.library_content_members.iter().any(|x| x == name)) {
        return ("library-asset", "asset", false, None);
    }
    if exporter::is_html_name(name) {
        let prefix = read_prefix();
        if is_mixed_account_html(name, &prefix)
            || (manifest.is_some()
                && !name.contains('/')
                && name.eq_ignore_ascii_case("index.html"))
        {
            return (
                "mixed-account-html",
                "unretained-by-default",
                true,
                Some("account-wide HTML mixes multiple conversations".to_owned()),
            );
        }
        return ("conversation-document", "record", false, None);
    }
    if exporter::is_markdown_name(name) {
        return ("conversation-document", "record", false, None);
    }
    if is_account_metadata_member(name) {
        return ("account-metadata", "metadata", false, None);
    }
    if is_json_member(name) {
        return ("conversation-shard", "decomposed", false, None);
    }
    if name.ends_with(".dat") {
        return ("library-asset", "asset", false, None);
    }
    ("unrecognized", "unretained-by-default", false, None)
}

fn discover_dir_members(root: &Path) -> Result<Vec<DirMember>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    discover_dir_rec(root, root, 0, &mut out, &mut seen)?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn discover_dir_rec(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<DirMember>,
    seen: &mut HashSet<String>,
) -> Result<()> {
    if depth > 128 {
        bail!("supplied input directory exceeds depth bound");
    }
    for entry in fs::read_dir(dir).with_context(|| format!("read directory {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!(
                "supplied input directory contains symlink: {}",
                path.display()
            );
        }
        if ft.is_dir() {
            discover_dir_rec(root, &path, depth + 1, out, seen)?;
            continue;
        }
        if !ft.is_file() {
            bail!(
                "supplied input directory contains non-regular member: {}",
                path.display()
            );
        }
        let rel = path
            .strip_prefix(root)?
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 directory member: {}", path.display()))?;
        let name = normalize_member_name(rel)?;
        if !seen.insert(name.clone()) {
            bail!("duplicate normalized member name {name}");
        }
        let size = fs::metadata(&path)?.len();
        out.push(DirMember { name, path, size });
    }
    Ok(())
}

fn normalize_member_name(name: &str) -> Result<String> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') || name.starts_with('/') {
        bail!("invalid relative member name: {name:?}");
    }
    let mut parts = Vec::new();
    for seg in name.split('/') {
        match seg {
            "" | "." => {}
            ".." => bail!("member name escapes container: {name}"),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        bail!("empty member name after normalization");
    }
    Ok(parts.join("/"))
}

fn looks_like_cos_directory(root: &Path) -> Result<bool> {
    if root.join("meta.json").is_file() {
        return Ok(true);
    }
    let mut has_cos_child = false;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("meta.json").is_file() {
            has_cos_child = true;
            break;
        }
    }
    Ok(has_cos_child)
}

fn discover_cos_sessions(root: &Path) -> Result<Vec<PathBuf>> {
    if root.join("meta.json").is_file() || root.join("events.jsonl").is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!("COS directory contains symlink: {}", entry.path().display());
        }
        if ft.is_dir() {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn rel_member_name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn parse_manifest_selection(value: &Value) -> Result<ManifestSelection> {
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow!("export_manifest.json must be an object"))?;
    let logical = obj
        .get("logical_files")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("export_manifest.json has no logical_files"))?;
    let extract_files = |entry: &Value| -> Result<Vec<String>> {
        let arr = entry
            .get("files")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("manifest logical_files entry has no files array"))?;
        arr.iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| anyhow!("manifest file entry is not a string"))
                    .and_then(normalize_member_name)
            })
            .collect()
    };
    let conversation_members = logical
        .get("conversations.json")
        .map(extract_files)
        .transpose()?
        .unwrap_or_default();
    let library_metadata_members = logical
        .get("library_files.json")
        .map(extract_files)
        .transpose()?
        .unwrap_or_default();
    let mut library_content_members = Vec::new();
    for (k, v) in logical {
        if k.ends_with(".dat") {
            library_content_members.extend(extract_files(v)?);
        }
    }
    library_content_members.sort();
    Ok(ManifestSelection {
        conversation_members,
        library_metadata_members,
        library_content_members,
    })
}

fn parse_library_assocs(value: &Value) -> HashMap<String, LibraryFileAssoc> {
    let Some(entries) = value.as_array() else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let file_id = obj
            .get("file_id")
            .and_then(Value::as_str)
            .or_else(|| entry["id"]["id"].as_str())
            .or_else(|| obj.get("artifact_id").and_then(Value::as_str))
            .map(str::to_owned);
        let Some(file_id) = file_id else {
            continue;
        };
        let get_str = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        map.insert(
            file_id.clone(),
            LibraryFileAssoc {
                file_id: Some(file_id),
                backing: get_str("backing_conversation_id"),
                originating: get_str("origination_thread_id")
                    .or_else(|| get_str("initiating_conversation_id")),
                origin_message: get_str("origination_message_id"),
            },
        );
    }
    map
}

fn lookup_library_assoc(
    associations: &HashMap<String, LibraryFileAssoc>,
    member: &str,
) -> Option<LibraryFileAssoc> {
    let base = member.rsplit('/').next().unwrap_or(member);
    associations
        .get(member)
        .or_else(|| associations.get(base))
        .or_else(|| base.strip_suffix(".dat").and_then(|s| associations.get(s)))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn parse_close_event(stream: &[u8]) -> CloseEvent {
        let mut cursor = 0usize;
        let mut close = None;
        while cursor < stream.len() {
            let nl = stream[cursor..]
                .iter()
                .position(|&b| b == b'\n')
                .expect("newline-terminated header");
            let line = &stream[cursor..cursor + nl];
            cursor += nl + 1;
            let value: Value = serde_json::from_slice(line).expect("valid JSON event");
            match value["kind"].as_str().unwrap_or("") {
                "object" => {
                    let len = value["bytes"].as_u64().expect("object bytes") as usize;
                    cursor += len + 1;
                }
                "close" => {
                    close = Some(serde_json::from_value::<CloseEvent>(value).unwrap());
                }
                _ => {}
            }
        }
        close.expect("stream must end with close event")
    }

    #[test]
    fn scan_bytes_halts_plain_file_with_budget_gap() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("conversations.json");
        let body = format!("[{{\"id\":\"c1\",\"pad\":\"{}\"}}]", "x".repeat(256));
        fs::write(&path, body).unwrap();

        let mut opts = IntakeOptions::new(vec![path], InputFormat::Openai);
        opts.scan_bytes = Some(32);
        let mut out = Vec::new();
        run(&opts, &mut out).unwrap();

        let close = parse_close_event(&out);
        assert_eq!(close.gaps.len(), 1);
        assert_eq!(close.gaps[0].reason, "scan-bytes-bound");
    }

    #[test]
    fn decoded_bytes_halts_json_exporter_and_cos_with_budget_gap() {
        let temp = TempDir::new().unwrap();

        let json_path = temp.path().join("shard.json");
        let json_body = format!("[{{\"id\":\"c1\",\"pad\":\"{}\"}}]", "a".repeat(256));
        fs::write(&json_path, json_body).unwrap();
        let mut json_opts = IntakeOptions::new(vec![json_path], InputFormat::Openai);
        json_opts.decoded_bytes = Some(20);
        let mut json_out = Vec::new();
        run(&json_opts, &mut json_out).unwrap();
        let json_close = parse_close_event(&json_out);
        assert!(json_close
            .gaps
            .iter()
            .any(|g| g.reason == "decoded-bytes-bound"));
        assert!(!json_close
            .gaps
            .iter()
            .any(|g| g.reason == "malformed-record"));

        let md_path = temp.path().join("chat.md");
        fs::write(&md_path, "# Title\n".repeat(64)).unwrap();
        let mut md_opts = IntakeOptions::new(vec![md_path], InputFormat::ChatgptExporter);
        md_opts.decoded_bytes = Some(16);
        let mut md_out = Vec::new();
        run(&md_opts, &mut md_out).unwrap();
        let md_close = parse_close_event(&md_out);
        assert_eq!(md_close.gaps.len(), 1);
        assert_eq!(md_close.gaps[0].reason, "decoded-bytes-bound");

        let cos_dir = temp.path().join("cos-session");
        fs::create_dir_all(cos_dir.join("messages")).unwrap();
        fs::write(
            cos_dir.join("meta.json"),
            format!(
                "{{\"conversationId\":\"conv-1\",\"title\":\"{}\"}}",
                "t".repeat(128)
            ),
        )
        .unwrap();
        let mut cos_opts = IntakeOptions::new(vec![cos_dir], InputFormat::Cos);
        cos_opts.decoded_bytes = Some(24);
        let mut cos_out = Vec::new();
        run(&cos_opts, &mut cos_out).unwrap();
        let cos_close = parse_close_event(&cos_out);
        assert!(cos_close
            .gaps
            .iter()
            .any(|g| g.reason == "decoded-bytes-bound"));
        assert!(!cos_close
            .gaps
            .iter()
            .any(|g| g.reason == "malformed-cos-meta"));
    }

    #[cfg(feature = "zip")]
    #[test]
    fn zip_exporter_document_enforces_decoded_bytes_and_record_bound() {
        let temp = TempDir::new().unwrap();
        let zip_path = temp.path().join("exporter.zip");
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("chat.md", opts).unwrap();
            writer.write_all(&[b'a'; 4096]).unwrap();
            writer.finish().unwrap();
        }

        let mut decoded_opts =
            IntakeOptions::new(vec![zip_path.clone()], InputFormat::ChatgptExporter);
        decoded_opts.decoded_bytes = Some(128);
        let mut decoded_out = Vec::new();
        run(&decoded_opts, &mut decoded_out).unwrap();
        let decoded_close = parse_close_event(&decoded_out);
        assert!(decoded_close
            .gaps
            .iter()
            .any(|g| g.reason == "decoded-bytes-bound"));

        let mut record_opts = IntakeOptions::new(vec![zip_path], InputFormat::ChatgptExporter);
        record_opts.max_record_bytes = Some(128);
        let mut record_out = Vec::new();
        run(&record_opts, &mut record_out).unwrap();
        let record_close = parse_close_event(&record_out);
        assert!(record_close
            .gaps
            .iter()
            .any(|g| g.reason == "record-bytes-bound"));
    }

    #[cfg(feature = "zip")]
    #[test]
    fn zip_span_source_reads_contiguous_spans_without_rewinding() {
        let temp = TempDir::new().unwrap();
        let zip_path = temp.path().join("spans.zip");
        let payload = b"0123456789abcdefghijKLMNOPQRSTUVWXYZ";
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("data.json", opts).unwrap();
            writer.write_all(payload).unwrap();
            writer.finish().unwrap();
        }
        let shared = SharedZipFile::new(fs::File::open(&zip_path).unwrap()).unwrap();
        let mut cursor_archive = ZipArchive::new(shared).unwrap();
        let fallback_archive = cursor_archive.clone();
        let mut source = ZipSpanSource::new(&mut cursor_archive, fallback_archive, 0);

        let spans = [
            ByteSpan { start: 0, end: 10 },
            ByteSpan { start: 10, end: 20 },
            ByteSpan { start: 25, end: 36 },
        ];
        for span in spans {
            let mut out = Vec::new();
            source.copy_span(span, &mut out).unwrap();
            assert_eq!(out, &payload[span.start as usize..span.end as usize]);
        }
        assert_eq!(source.rewinds, 0, "ascending spans must not rewind");

        let seq_hashes = source.hash_spans_sequential(&spans).unwrap();
        for (span, digest) in spans.iter().zip(seq_hashes.iter()) {
            let expected = hex_sha256(&Sha256::digest(
                &payload[span.start as usize..span.end as usize],
            ));
            assert_eq!(digest, &expected);
        }

        let mut rewound = Vec::new();
        source
            .copy_span(ByteSpan { start: 4, end: 12 }, &mut rewound)
            .unwrap();
        assert_eq!(rewound, &payload[4..12]);
        assert_eq!(source.rewinds, 1);
    }
}
