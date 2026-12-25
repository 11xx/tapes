//! Stateless backward pages of normalized file-backed session evidence.
use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::backend::{self, Backend};
use chrono::Utc;

use crate::content::{self, ContentInventory};
use crate::model::{
    ByteSpan, Launch, Model, ReadEvidence, ReadGap, ReadRange, ReadRangeKind, RecordRef, Session,
    Turn, TurnKind,
};
use crate::Selection;

pub const DEFAULT_BYTES: usize = 64 * 1024;
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
pub const PAGE_SCHEMA: &str = "tapes-page/12";
pub const HISTORY_SEARCH_SCHEMA: &str = "tapes-history-search/11";
pub const METADATA_HISTORY_SCHEMA: &str = "tapes-metadata-history/11";
const MAX_CURSOR_BYTES: usize = 16 * 1024;
const MAX_PAGES: usize = 32;
const MAX_RESULTS: usize = 100;
const EXCERPT_CHARS: usize = 600;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageProjection {
    Transcript,
    Models,
}

impl PageProjection {
    fn options(self) -> Vec<String> {
        match self {
            Self::Transcript => vec!["transcript".to_owned()],
            Self::Models => vec!["models-only".to_owned()],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StrictCursor {
    session: String,
    store: String,
    device: u64,
    inode: u64,
    size: u64,
    modified: i64,
    nanos: i64,
    changed: i64,
    changed_nanos: i64,
    end: u64,
    discard_suffix: bool,
}

impl StrictCursor {
    fn at_end(session: &Session, path: &Path, metadata: &Metadata) -> Self {
        Self {
            session: session.id.clone(),
            store: path.display().to_string(),
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: metadata.mtime(),
            nanos: metadata.mtime_nsec(),
            changed: metadata.ctime(),
            changed_nanos: metadata.ctime_nsec(),
            end: metadata.len(),
            discard_suffix: false,
        }
    }

    fn resume(self, cursor: Option<&str>) -> Result<Self> {
        let Some(cursor) = cursor else {
            return Ok(self);
        };
        if cursor.len() > MAX_CURSOR_BYTES {
            bail!("invalid oversized history cursor");
        }
        let parsed: Self = serde_json::from_str(cursor).context("invalid history cursor")?;
        let mut expected = self;
        expected.end = parsed.end;
        expected.discard_suffix = parsed.discard_suffix;
        if parsed != expected || parsed.end > expected.size {
            bail!("history source changed or cursor belongs to another recording; restart without --cursor");
        }
        Ok(parsed)
    }

    fn matches_file(&self, metadata: &Metadata) -> bool {
        metadata.dev() == self.device
            && metadata.ino() == self.inode
            && metadata.len() == self.size
            && metadata.mtime() == self.modified
            && metadata.mtime_nsec() == self.nanos
            && metadata.ctime() == self.changed
            && metadata.ctime_nsec() == self.changed_nanos
    }
}

const PIN_REQUEST: &str = "pin";
const MAX_PIN_BYTES: u64 = 256 * MAX_BYTES as u64;

/// Initiate a pinned walk, or continue the mode carried by an existing cursor.
pub fn walk_cursor(pin: bool, cursor: Option<&str>) -> Result<Option<&str>> {
    if pin && cursor.is_some() {
        bail!("--pin cannot be used with --cursor; restart with --pin to pin a recording");
    }
    if !pin && cursor == Some(PIN_REQUEST) {
        bail!("invalid history cursor");
    }
    Ok(if pin { Some(PIN_REQUEST) } else { cursor })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
enum Cursor {
    Strict(StrictCursor),
    Pinned(PinnedCursor),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PinnedCursor {
    session: String,
    store: String,
    device: u64,
    inode: u64,
    end: u64,
    chunk: u64,
    digests: String,
    prefix_sha256: String,
    revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    launch: Option<Launch>,
    next_end: u64,
    discard_suffix: bool,
}

#[derive(Debug, Serialize)]
pub struct PinEvidence {
    pub chunk_bytes: u64,
    pub chunks: usize,
    pub pinned_bytes: u64,
    pub verification_bytes: usize,
    pub verified: Vec<ByteSpan>,
}

fn chunk_size(end: u64, bytes: usize) -> Result<u64> {
    if end > MAX_PIN_BYTES {
        bail!("--pin supports prefixes up to 1GiB; page a captured copy with --native-store");
    }
    Ok((bytes as u64).max(end.div_ceil(256)))
}

fn chunk_span(end: u64, chunk: u64, index: u64) -> ByteSpan {
    ByteSpan {
        start: end.saturating_sub((index + 1) * chunk),
        end: end.saturating_sub(index * chunk),
    }
}

impl PinnedCursor {
    fn capture(
        file: &mut File,
        state: &StrictCursor,
        bytes: usize,
        launch: Option<Launch>,
    ) -> Result<(Self, Vec<u8>)> {
        let chunk = chunk_size(state.size, bytes)?;
        let count = state.size.div_ceil(chunk) as usize;
        let mut hashes = vec![[0u8; 32]; count];
        let mut whole = Sha256::new();
        let mut partial = Sha256::new();
        let mut tail = Vec::with_capacity(chunk as usize);
        let mut buffer = vec![0; 256 * 1024];
        let mut offset = 0;
        file.seek(SeekFrom::Start(0))?;
        while offset < state.size {
            let index = (state.size - 1 - offset) / chunk;
            let span = chunk_span(state.size, chunk, index);
            let n = buffer.len().min((span.end - offset) as usize);
            file.read_exact(&mut buffer[..n])?;
            whole.update(&buffer[..n]);
            partial.update(&buffer[..n]);
            if index == 0 {
                tail.extend_from_slice(&buffer[..n]);
            }
            offset += n as u64;
            if offset == span.end {
                hashes[index as usize] = partial.finalize_reset().into();
            }
        }
        let prefix = crate::model::SourcePrefixDigest::sha256(whole.finalize().into(), state.size);
        Ok((
            Self {
                session: state.session.clone(),
                store: state.store.clone(),
                device: state.device,
                inode: state.inode,
                end: state.size,
                chunk,
                digests: STANDARD.encode(hashes.concat()),
                prefix_sha256: prefix.value,
                revision: cursor_revision(state),
                launch,
                next_end: state.size,
                discard_suffix: false,
            },
            tail,
        ))
    }

    fn matches_file(&self, metadata: &Metadata) -> bool {
        metadata.dev() == self.device && metadata.ino() == self.inode && metadata.len() >= self.end
    }

    fn validate(&self, state: &StrictCursor) -> Result<Vec<u8>> {
        let hashes = STANDARD
            .decode(&self.digests)
            .context("invalid pin digests")?;
        if self.session != state.session
            || self.store != state.store
            || self.device != state.device
            || self.inode != state.inode
            || state.size < self.end
        {
            bail!("history source changed or cursor belongs to another recording; restart without --cursor");
        }
        if self.end > MAX_PIN_BYTES
            || self.chunk == 0
            || self.chunk > MAX_BYTES as u64
            || self.end.div_ceil(self.chunk) > 256
            || self.next_end > self.end
            || hashes.len() != self.end.div_ceil(self.chunk) as usize * 32
            || self.prefix_sha256.len() != 64
        {
            bail!("invalid pinned history cursor");
        }
        Ok(hashes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelObservation {
    pub model: Model,
    pub timestamp: Option<chrono::DateTime<chrono::Utc>>,
    pub span: ByteSpan,
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub schema: &'static str,
    pub session: Session,
    pub start: u64,
    pub end: u64,
    pub source_bytes: u64,
    pub bytes_read: usize,
    pub alignment_bytes: usize,
    pub skipped_records: usize,
    pub skipped_fragment_bytes: usize,
    pub read: ReadEvidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<PinEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentInventory>,
    pub turns: Vec<Turn>,
    pub models: Vec<ModelObservation>,
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

pub fn page(selection: Selection<'_>, cursor: Option<&str>, bytes: usize) -> Result<Page> {
    page_with_backends(&backend::backends(), selection, cursor, bytes)
}

/// Read history using only the supplied backends.
pub fn page_with_backends(
    backends: &[Box<dyn Backend>],
    selection: Selection<'_>,
    cursor: Option<&str>,
    bytes: usize,
) -> Result<Page> {
    let resolved = selection.resolve(backends)?;
    let mut page =
        backends[resolved.backend_index].history_page(&resolved.session, cursor, bytes)?;
    page.notes
        .extend(resolved.diagnostics.latest_warnings(&resolved.session));
    Ok(page)
}

pub(crate) fn read_file(
    session: &Session,
    harness: &str,
    path: &Path,
    cursor: Option<&str>,
    bytes: usize,
    projection: PageProjection,
    normalize: impl FnOnce(&[Value], &[ByteSpan], &str) -> (Vec<Turn>, Vec<ModelObservation>),
) -> Result<Page> {
    if !(1024..=MAX_BYTES).contains(&bytes) {
        bail!(
            "page bytes must be between 1KiB and {}",
            crate::byte_size::ByteSize::new(MAX_BYTES as u64)
        );
    }
    let mut file = crate::backend::open_regular_file(path)
        .with_context(|| format!("open {}", path.display()))?;
    let metadata = file.metadata()?;
    let opening = crate::backend::head_jsonl_from(&mut file, metadata.len())?;
    let mut identity = crate::backend::NativeIdentity::new(harness, &session.id);
    for value in &opening.values {
        identity.check(value)?;
    }
    let current = StrictCursor::at_end(session, path, &metadata);
    let mut cached_tail = None;
    let mut state = if cursor == Some(PIN_REQUEST) {
        let (pin, tail) = PinnedCursor::capture(&mut file, &current, bytes, session.launch)?;
        cached_tail = Some(tail);
        Cursor::Pinned(pin)
    } else if let Some(raw) = cursor {
        if raw.len() > MAX_CURSOR_BYTES {
            bail!("invalid oversized history cursor");
        }
        let mut value: Value = serde_json::from_str(raw).context("invalid history cursor")?;
        if value.get("mode").is_none() {
            value
                .as_object_mut()
                .context("invalid history cursor")?
                .insert("mode".into(), Value::String("strict".into()));
        }
        let parsed: Cursor = serde_json::from_value(value).context("invalid history cursor")?;
        match &parsed {
            Cursor::Strict(_) => {
                current.clone().resume(Some(raw))?;
            }
            Cursor::Pinned(pin) => {
                pin.validate(&current)?;
            }
        }
        parsed
    } else {
        Cursor::Strict(current)
    };
    let (end, discard_suffix) = match &state {
        Cursor::Strict(s) => (s.end, s.discard_suffix),
        Cursor::Pinned(s) => (s.next_end, s.discard_suffix),
    };
    let window_start = end.saturating_sub(bytes as u64);
    let mut alignment_bytes = usize::from(window_start > 0);
    let read_start = window_start.saturating_sub(1);
    let mut pin_evidence = None;
    let mut pin_hashes: Option<Vec<u8>> = None;
    let mut verified_chunks = HashSet::<u64>::new();
    let (data, aligned) = match &state {
        Cursor::Strict(_) => {
            file.seek(SeekFrom::Start(read_start))?;
            let mut raw = vec![0; (end - read_start) as usize];
            file.read_exact(&mut raw)?;
            let aligned = window_start == 0 || raw[0] == b'\n';
            (raw[alignment_bytes..].to_vec(), aligned)
        }
        Cursor::Pinned(pin) => {
            let hashes = pin.validate(&StrictCursor::at_end(session, path, &metadata))?;
            let mut raw = Vec::new();
            let mut verified = Vec::new();
            let mut verification_bytes = 0;
            if end > read_start {
                let first = (pin.end - end) / pin.chunk;
                let last = (pin.end - 1 - read_start) / pin.chunk;
                for index in (first..=last).rev() {
                    let span = chunk_span(pin.end, pin.chunk, index);
                    let data = if index == 0 && cached_tail.is_some() {
                        cached_tail.take().unwrap()
                    } else {
                        file.seek(SeekFrom::Start(span.start))?;
                        let mut data = vec![0; (span.end - span.start) as usize];
                        file.read_exact(&mut data)?;
                        data
                    };
                    let digest: [u8; 32] = Sha256::digest(&data).into();
                    if digest.as_slice() != &hashes[index as usize * 32..(index as usize + 1) * 32]
                    {
                        bail!("history source changed inside the pinned prefix (bytes {}..{}); restart without --cursor, or page a captured copy with --native-store", span.start, span.end);
                    }
                    verified_chunks.insert(index);
                    verification_bytes += data.len();
                    let lo = read_start.max(span.start) - span.start;
                    let hi = end.min(span.end) - span.start;
                    raw.extend_from_slice(&data[lo as usize..hi as usize]);
                    verified.push(span);
                }
            }
            let aligned = window_start == 0 || raw[0] == b'\n';
            pin_evidence = Some(PinEvidence {
                chunk_bytes: pin.chunk,
                chunks: hashes.len() / 32,
                pinned_bytes: pin.end,
                verification_bytes,
                verified,
            });
            pin_hashes = Some(hashes);
            (raw[alignment_bytes..].to_vec(), aligned)
        }
    };
    let mut discard_suffix = discard_suffix;
    let mut finish = data.len();
    let mut skipped_fragment_bytes = 0;
    if discard_suffix {
        if let Some(newline) = data.iter().rposition(|b| *b == b'\n') {
            finish = newline + 1;
            skipped_fragment_bytes += data.len() - finish;
            discard_suffix = false;
        } else {
            finish = 0;
            skipped_fragment_bytes += data.len();
        }
    }
    let start_index = if aligned {
        0
    } else {
        data[..finish]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(finish, |i| i + 1)
    };
    let mut start = window_start + start_index as u64;
    let mut full_page_fragment = false;
    let mut verified_oversized_span = None;
    let mut bytes_read = data.len();
    let mut effective_window_start = window_start;
    if start_index == finish && window_start > 0 && finish == data.len() {
        let verified_start = if projection == PageProjection::Models {
            inspect_oversized_non_model_line(
                &mut file,
                harness,
                &session.id,
                window_start,
                end,
                data.last() == Some(&b'\n'),
                bytes,
                &state,
                pin_hashes.as_deref(),
                &mut verified_chunks,
                pin_evidence.as_mut(),
            )?
        } else {
            None
        };
        if let Some(line_start) = verified_start {
            // Validated as a complete non-model JSON object via bounded streaming.
            start = line_start;
            effective_window_start = line_start;
            alignment_bytes = usize::from(line_start > 0);
            bytes_read = (end - line_start) as usize;
            discard_suffix = false;
            verified_oversized_span = Some(ByteSpan {
                start: line_start,
                end,
            });
        } else {
            // No whole record fits. Advance through its bytes explicitly without
            // inventing a normalized record from either fragment.
            skipped_fragment_bytes = data.len();
            discard_suffix = true;
            start = window_start;
            full_page_fragment = true;
        }
    }
    let (values, mut spans, skipped_records, mut gaps) = if verified_oversized_span.is_some() {
        (Vec::new(), Vec::new(), 0, Vec::new())
    } else {
        parse_records(
            &data[start_index..finish],
            window_start + start_index as u64,
        )
    };
    if full_page_fragment {
        gaps.push(ReadGap {
            span: ByteSpan {
                start: window_start,
                end,
            },
            reason: "oversized-record-fragment".to_owned(),
        });
    } else if verified_oversized_span.is_none() {
        if start_index > 0 {
            gaps.push(ReadGap {
                span: ByteSpan {
                    start: window_start,
                    end: window_start + start_index as u64,
                },
                reason: "discarded-partial-record".to_owned(),
            });
        }
        if finish < data.len() {
            gaps.push(ReadGap {
                span: ByteSpan {
                    start: window_start + finish as u64,
                    end,
                },
                reason: "discarded-partial-suffix".to_owned(),
            });
        }
    }
    let revision = match &state {
        Cursor::Strict(s) => cursor_revision(s),
        Cursor::Pinned(s) => s.revision.clone(),
    };
    let launch = match &state {
        Cursor::Strict(_) => session.launch,
        Cursor::Pinned(pin) => pin.launch,
    };
    for value in &values {
        identity.check(value)?;
    }
    let (mut turns, models) = normalize(&values, &spans, &revision);
    if let Some(span) = verified_oversized_span {
        spans.push(span);
    }
    for (ordinal, turn) in turns.iter_mut().enumerate() {
        turn.ordinal = ordinal;
        turn.establish_origin(launch);
    }
    let after = std::fs::metadata(path)?;
    if !match &state {
        Cursor::Strict(s) => s.matches_file(&after),
        Cursor::Pinned(s) => s.matches_file(&after),
    } {
        bail!("history source changed during the page read; restart without --cursor");
    }
    let (source_length, source_prefix_digest) = match &mut state {
        Cursor::Strict(s) => {
            s.end = start;
            s.discard_suffix = discard_suffix;
            (s.size, None)
        }
        Cursor::Pinned(s) => {
            s.next_end = start;
            s.discard_suffix = discard_suffix;
            (
                s.end,
                Some(crate::model::SourcePrefixDigest {
                    algorithm: crate::model::DigestAlgorithm::Sha256,
                    value: s.prefix_sha256.clone(),
                    span: ByteSpan {
                        start: 0,
                        end: s.end,
                    },
                }),
            )
        }
    };
    let next_cursor = (start > 0)
        .then(|| serde_json::to_string(&state))
        .transpose()?;
    let mut ranges = Vec::with_capacity(2);
    if effective_window_start > 0 {
        ranges.push(ReadRange {
            kind: ReadRangeKind::Alignment,
            span: ByteSpan {
                start: effective_window_start - 1,
                end: effective_window_start,
            },
        });
    }
    ranges.push(ReadRange {
        kind: ReadRangeKind::Tail,
        span: ByteSpan {
            start: effective_window_start,
            end,
        },
    });
    if let Some(pin) = &pin_evidence {
        ranges.extend(pin.verified.iter().map(|span| ReadRange {
            kind: ReadRangeKind::Verification,
            span: *span,
        }));
    }
    let read = ReadEvidence {
        source_length,
        configured_bound: bytes as u64,
        coordinate_domain: "file-byte-range".to_owned(),
        source_revision: Some(revision),
        source_prefix_digest,
        source_prefix_sha256: None,
        producer: session.source.producer.clone(),
        projection: PAGE_SCHEMA.to_owned(),
        projection_options: projection.options(),
        observed_at: Utc::now(),
        records: spans,
        ranges,
        context_records: Vec::new(),
        gaps,
        unmapped: None,
        record_sha256: Vec::new(),
        reader: Some(crate::reader::identity()),
    };
    let mut generation = session.clone();
    generation.launch = launch;
    Ok(Page {
        schema: PAGE_SCHEMA,
        session: generation,
        start,
        end,
        source_bytes: source_length,
        bytes_read,
        alignment_bytes,
        skipped_records,
        skipped_fragment_bytes,
        read,
        pin: pin_evidence,
        content: content::inventory(&turns),
        turns,
        models,
        next_cursor,
        notes: Vec::new(),
    })
}

const STREAM_CHUNK_CAP: usize = 64 * 1024;
const MAX_JSON_DEPTH: usize = 256;
const MAX_META_KEY_BYTES: usize = 32;
const MAX_META_VALUE_BYTES: usize = 128;

#[allow(clippy::too_many_arguments)]
fn inspect_oversized_non_model_line(
    file: &mut File,
    harness: &str,
    session_id: &str,
    window_start: u64,
    end: u64,
    trailing_newline: bool,
    bytes: usize,
    state: &Cursor,
    pin_hashes: Option<&[u8]>,
    verified_chunks: &mut HashSet<u64>,
    mut pin_evidence: Option<&mut PinEvidence>,
) -> Result<Option<u64>> {
    if !matches!(harness, "codex" | "antigravity" | "claude") {
        return Ok(None);
    }
    let chunk_cap = bytes.clamp(1, STREAM_CHUNK_CAP);
    let min_start = end.saturating_sub(crate::backend::FULL_RECORD_BYTES);
    let mut buf = vec![0u8; chunk_cap];

    let mut pos = window_start;
    let mut line_start = None;
    while pos > min_start {
        let step = ((pos - min_start) as usize).min(chunk_cap);
        let read_at = pos - step as u64;
        read_verified_range(
            file,
            state,
            pin_hashes,
            verified_chunks,
            pin_evidence.as_deref_mut(),
            read_at,
            &mut buf[..step],
            chunk_cap,
        )?;
        if let Some(newline) = buf[..step].iter().rposition(|b| *b == b'\n') {
            line_start = Some(read_at + newline as u64 + 1);
            break;
        }
        pos = read_at;
    }
    let line_start = match line_start {
        Some(start) => start,
        None if min_start == 0 => 0,
        None => return Ok(None),
    };
    let content_end = if trailing_newline {
        end.saturating_sub(1)
    } else {
        end
    };
    if content_end <= line_start {
        return Ok(None);
    }

    let mut scanner = OversizedNonModelScanner::new();
    let mut scan_pos = line_start;
    while scan_pos < content_end {
        let step = ((content_end - scan_pos) as usize).min(chunk_cap);
        read_verified_range(
            file,
            state,
            pin_hashes,
            verified_chunks,
            pin_evidence.as_deref_mut(),
            scan_pos,
            &mut buf[..step],
            chunk_cap,
        )?;
        if !scanner.feed(&buf[..step]) {
            return Ok(None);
        }
        scan_pos += step as u64;
    }
    if scanner.is_verified_non_model(harness, session_id) {
        Ok(Some(line_start))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn read_verified_range(
    file: &mut File,
    state: &Cursor,
    pin_hashes: Option<&[u8]>,
    verified_chunks: &mut HashSet<u64>,
    mut pin_evidence: Option<&mut PinEvidence>,
    offset: u64,
    dest: &mut [u8],
    chunk_cap: usize,
) -> Result<()> {
    if dest.is_empty() {
        return Ok(());
    }
    let range_end = offset + dest.len() as u64;
    if let (Cursor::Pinned(pin), Some(hashes)) = (state, pin_hashes) {
        if range_end > pin.end {
            bail!("history source changed inside the pinned prefix; restart without --cursor");
        }
        let first = (pin.end - range_end) / pin.chunk;
        let last = (pin.end - 1 - offset) / pin.chunk;
        let mut scratch = Vec::new();
        for index in (first..=last).rev() {
            if !verified_chunks.insert(index) {
                continue;
            }
            let span = chunk_span(pin.end, pin.chunk, index);
            if scratch.is_empty() {
                scratch.resize(chunk_cap, 0);
            }
            let mut hasher = Sha256::new();
            let mut cursor = span.start;
            file.seek(SeekFrom::Start(cursor))?;
            while cursor < span.end {
                let n = ((span.end - cursor) as usize).min(scratch.len());
                file.read_exact(&mut scratch[..n])?;
                hasher.update(&scratch[..n]);
                cursor += n as u64;
            }
            let digest: [u8; 32] = hasher.finalize().into();
            if digest.as_slice() != &hashes[index as usize * 32..(index as usize + 1) * 32] {
                bail!(
                    "history source changed inside the pinned prefix (bytes {}..{}); restart without --cursor, or page a captured copy with --native-store",
                    span.start,
                    span.end
                );
            }
            if let Some(evidence) = pin_evidence.as_deref_mut() {
                evidence.verification_bytes += (span.end - span.start) as usize;
                evidence.verified.push(span);
            }
        }
    }
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(dest)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Object,
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureField {
    Type,
    SessionId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringRole {
    Key,
    Value(Option<CaptureField>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NumState {
    AfterMinus,
    AfterZero,
    IntDigits,
    AfterDot,
    FracDigits,
    AfterExp,
    AfterExpSign,
    ExpDigits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StrMode {
    Normal,
    Escape,
    Unicode(u8, u16),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanState {
    RootObject,
    ObjectKeyOrEnd,
    ObjectKey,
    ObjectColon,
    Value,
    ArrayValueOrEnd,
    AfterValue,
    TrailingWs,
    Literal(&'static [u8], usize),
    Number(NumState),
    InString,
}

/// Bounded streaming RFC 8259 JSON object validator and top-level metadata
/// inspector for oversized JSONL lines under `PageProjection::Models`.
struct OversizedNonModelScanner {
    state: ScanState,
    containers: Vec<Container>,
    capturing: Option<CaptureField>,
    str_role: StringRole,
    str_mode: StrMode,
    str_utf8_rem: u8,
    str_utf8_min: u8,
    str_utf8_max: u8,
    pending_high_surrogate: bool,
    capture_buf: Vec<u8>,
    capture_overflow: bool,
    capture_escaped: bool,
    type_key_count: usize,
    record_type: Option<String>,
    session_id_key_count: usize,
    session_id_value: Option<String>,
    saw_message_key: bool,
    meta_uncertain: bool,
}

impl OversizedNonModelScanner {
    fn new() -> Self {
        Self {
            state: ScanState::RootObject,
            containers: Vec::new(),
            capturing: None,
            str_role: StringRole::Key,
            str_mode: StrMode::Normal,
            str_utf8_rem: 0,
            str_utf8_min: 0x80,
            str_utf8_max: 0xBF,
            pending_high_surrogate: false,
            capture_buf: Vec::new(),
            capture_overflow: false,
            capture_escaped: false,
            type_key_count: 0,
            record_type: None,
            session_id_key_count: 0,
            session_id_value: None,
            saw_message_key: false,
            meta_uncertain: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> bool {
        for &byte in chunk {
            if !self.feed_byte(byte) {
                return false;
            }
        }
        true
    }

    fn is_verified_non_model(&self, harness: &str, session_id: &str) -> bool {
        if self.state != ScanState::TrailingWs || !self.containers.is_empty() || self.meta_uncertain
        {
            return false;
        }
        if self.type_key_count != 1 {
            return false;
        }
        let Some(record_type) = self.record_type.as_deref() else {
            return false;
        };
        match harness {
            "codex" => matches!(
                record_type,
                "response_item" | "event_msg" | "token_usage_record" | "compacted"
            ),
            "antigravity" => matches!(
                record_type,
                "USER_INPUT" | "GENERIC" | "SYSTEM_MESSAGE" | "CHECKPOINT"
            ),
            "claude" => {
                if self.saw_message_key || self.session_id_key_count > 1 {
                    return false;
                }
                if self.session_id_key_count == 1 {
                    let expected = session_id
                        .split_once("::")
                        .map_or(session_id, |(parent, _)| parent);
                    if self.session_id_value.as_deref() != Some(expected) {
                        return false;
                    }
                }
                matches!(
                    record_type,
                    "user"
                        | "system"
                        | "progress"
                        | "file-history-snapshot"
                        | "queue-operation"
                        | "summary"
                )
            }
            _ => false,
        }
    }

    fn start_string(&mut self, role: StringRole) {
        self.state = ScanState::InString;
        self.str_role = role;
        self.str_mode = StrMode::Normal;
        self.str_utf8_rem = 0;
        self.pending_high_surrogate = false;
        self.capture_buf.clear();
        self.capture_overflow = false;
        self.capture_escaped = false;
    }

    fn should_capture_string(&self) -> Option<usize> {
        if self.containers.len() != 1 {
            return None;
        }
        match self.str_role {
            StringRole::Key => Some(MAX_META_KEY_BYTES),
            StringRole::Value(Some(_)) => Some(MAX_META_VALUE_BYTES),
            StringRole::Value(None) => None,
        }
    }

    fn push_captured_byte(&mut self, byte: u8) {
        if let Some(cap) = self.should_capture_string() {
            if self.capture_buf.len() < cap {
                self.capture_buf.push(byte);
            } else {
                self.capture_overflow = true;
            }
        }
    }

    fn finish_string(&mut self) {
        if self.containers.len() == 1 {
            match self.str_role {
                StringRole::Key => {
                    if self.capture_escaped {
                        self.meta_uncertain = true;
                    } else if !self.capture_overflow {
                        if let Ok(key) = std::str::from_utf8(&self.capture_buf) {
                            match key {
                                "type" => {
                                    self.type_key_count += 1;
                                    if self.type_key_count > 1 {
                                        self.meta_uncertain = true;
                                    } else {
                                        self.capturing = Some(CaptureField::Type);
                                    }
                                }
                                "sessionId" => {
                                    self.session_id_key_count += 1;
                                    if self.session_id_key_count > 1 {
                                        self.meta_uncertain = true;
                                    } else {
                                        self.capturing = Some(CaptureField::SessionId);
                                    }
                                }
                                "message" => {
                                    self.saw_message_key = true;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                StringRole::Value(Some(field)) => {
                    if self.capture_escaped || self.capture_overflow {
                        self.meta_uncertain = true;
                    } else if let Ok(value) = std::str::from_utf8(&self.capture_buf) {
                        match field {
                            CaptureField::Type => self.record_type = Some(value.to_owned()),
                            CaptureField::SessionId => {
                                self.session_id_value = Some(value.to_owned());
                            }
                        }
                    } else {
                        self.meta_uncertain = true;
                    }
                }
                StringRole::Value(None) => {}
            }
        }
        self.state = match self.str_role {
            StringRole::Key => ScanState::ObjectColon,
            StringRole::Value(_) => ScanState::AfterValue,
        };
    }

    fn feed_byte(&mut self, byte: u8) -> bool {
        loop {
            match self.state {
                ScanState::RootObject => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    if byte == b'{' {
                        self.containers.push(Container::Object);
                        self.state = ScanState::ObjectKeyOrEnd;
                        return true;
                    }
                    return false;
                }
                ScanState::ObjectKeyOrEnd => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    if byte == b'}' {
                        self.containers.pop();
                        self.state = if self.containers.is_empty() {
                            ScanState::TrailingWs
                        } else {
                            ScanState::AfterValue
                        };
                        return true;
                    }
                    if byte == b'"' {
                        self.start_string(StringRole::Key);
                        return true;
                    }
                    return false;
                }
                ScanState::ObjectKey => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    if byte == b'"' {
                        self.start_string(StringRole::Key);
                        return true;
                    }
                    return false;
                }
                ScanState::ObjectColon => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    if byte == b':' {
                        self.state = ScanState::Value;
                        return true;
                    }
                    return false;
                }
                ScanState::ArrayValueOrEnd => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    if byte == b']' {
                        self.containers.pop();
                        self.state = if self.containers.is_empty() {
                            ScanState::TrailingWs
                        } else {
                            ScanState::AfterValue
                        };
                        return true;
                    }
                    self.state = ScanState::Value;
                }
                ScanState::Value => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    let capture = self.capturing.take();
                    match byte {
                        b'"' => {
                            self.start_string(StringRole::Value(capture));
                            return true;
                        }
                        b'{' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            if self.containers.len() >= MAX_JSON_DEPTH {
                                return false;
                            }
                            self.containers.push(Container::Object);
                            self.state = ScanState::ObjectKeyOrEnd;
                            return true;
                        }
                        b'[' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            if self.containers.len() >= MAX_JSON_DEPTH {
                                return false;
                            }
                            self.containers.push(Container::Array);
                            self.state = ScanState::ArrayValueOrEnd;
                            return true;
                        }
                        b't' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Literal(b"rue", 0);
                            return true;
                        }
                        b'f' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Literal(b"alse", 0);
                            return true;
                        }
                        b'n' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Literal(b"ull", 0);
                            return true;
                        }
                        b'-' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Number(NumState::AfterMinus);
                            return true;
                        }
                        b'0' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Number(NumState::AfterZero);
                            return true;
                        }
                        b'1'..=b'9' => {
                            if capture.is_some() {
                                self.meta_uncertain = true;
                            }
                            self.state = ScanState::Number(NumState::IntDigits);
                            return true;
                        }
                        _ => return false,
                    }
                }
                ScanState::AfterValue => {
                    if is_json_ws(byte) {
                        return true;
                    }
                    match (byte, self.containers.last().copied()) {
                        (b',', Some(Container::Object)) => {
                            self.state = ScanState::ObjectKey;
                            return true;
                        }
                        (b',', Some(Container::Array)) => {
                            self.state = ScanState::Value;
                            return true;
                        }
                        (b'}', Some(Container::Object)) | (b']', Some(Container::Array)) => {
                            self.containers.pop();
                            self.state = if self.containers.is_empty() {
                                ScanState::TrailingWs
                            } else {
                                ScanState::AfterValue
                            };
                            return true;
                        }
                        _ => return false,
                    }
                }
                ScanState::TrailingWs => return is_json_ws(byte),
                ScanState::Literal(expected, idx) => {
                    if byte != expected[idx] {
                        return false;
                    }
                    if idx + 1 == expected.len() {
                        self.state = ScanState::AfterValue;
                    } else {
                        self.state = ScanState::Literal(expected, idx + 1);
                    }
                    return true;
                }
                ScanState::Number(num_state) => match (num_state, byte) {
                    (NumState::AfterMinus, b'0') => {
                        self.state = ScanState::Number(NumState::AfterZero);
                        return true;
                    }
                    (NumState::AfterMinus, b'1'..=b'9') => {
                        self.state = ScanState::Number(NumState::IntDigits);
                        return true;
                    }
                    (NumState::AfterZero | NumState::IntDigits, b'.') => {
                        self.state = ScanState::Number(NumState::AfterDot);
                        return true;
                    }
                    (
                        NumState::AfterZero | NumState::IntDigits | NumState::FracDigits,
                        b'e' | b'E',
                    ) => {
                        self.state = ScanState::Number(NumState::AfterExp);
                        return true;
                    }
                    (NumState::IntDigits, b'0'..=b'9') => return true,
                    (NumState::AfterDot | NumState::FracDigits, b'0'..=b'9') => {
                        self.state = ScanState::Number(NumState::FracDigits);
                        return true;
                    }
                    (NumState::AfterExp, b'+' | b'-') => {
                        self.state = ScanState::Number(NumState::AfterExpSign);
                        return true;
                    }
                    (
                        NumState::AfterExp | NumState::AfterExpSign | NumState::ExpDigits,
                        b'0'..=b'9',
                    ) => {
                        self.state = ScanState::Number(NumState::ExpDigits);
                        return true;
                    }
                    (
                        NumState::AfterZero
                        | NumState::IntDigits
                        | NumState::FracDigits
                        | NumState::ExpDigits,
                        _,
                    ) => {
                        self.state = ScanState::AfterValue;
                    }
                    _ => return false,
                },
                ScanState::InString => return self.feed_string_byte(byte),
            }
        }
    }

    fn feed_string_byte(&mut self, byte: u8) -> bool {
        if self.str_utf8_rem > 0 {
            if !(self.str_utf8_min..=self.str_utf8_max).contains(&byte) {
                return false;
            }
            self.str_utf8_rem -= 1;
            self.str_utf8_min = 0x80;
            self.str_utf8_max = 0xBF;
            self.push_captured_byte(byte);
            return true;
        }
        match self.str_mode {
            StrMode::Normal => {
                if self.pending_high_surrogate {
                    if byte != b'\\' {
                        return false;
                    }
                    if self.should_capture_string().is_some() {
                        self.capture_escaped = true;
                    }
                    self.str_mode = StrMode::Escape;
                    return true;
                }
                match byte {
                    b'"' => {
                        self.finish_string();
                        true
                    }
                    b'\\' => {
                        if self.should_capture_string().is_some() {
                            self.capture_escaped = true;
                        }
                        self.str_mode = StrMode::Escape;
                        true
                    }
                    0x00..=0x1F => false,
                    0x20..=0x7F => {
                        self.push_captured_byte(byte);
                        true
                    }
                    0xC2..=0xDF => {
                        self.str_utf8_rem = 1;
                        self.str_utf8_min = 0x80;
                        self.str_utf8_max = 0xBF;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xE0 => {
                        self.str_utf8_rem = 2;
                        self.str_utf8_min = 0xA0;
                        self.str_utf8_max = 0xBF;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xE1..=0xEC | 0xEE..=0xEF => {
                        self.str_utf8_rem = 2;
                        self.str_utf8_min = 0x80;
                        self.str_utf8_max = 0xBF;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xED => {
                        self.str_utf8_rem = 2;
                        self.str_utf8_min = 0x80;
                        self.str_utf8_max = 0x9F;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xF0 => {
                        self.str_utf8_rem = 3;
                        self.str_utf8_min = 0x90;
                        self.str_utf8_max = 0xBF;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xF1..=0xF3 => {
                        self.str_utf8_rem = 3;
                        self.str_utf8_min = 0x80;
                        self.str_utf8_max = 0xBF;
                        self.push_captured_byte(byte);
                        true
                    }
                    0xF4 => {
                        self.str_utf8_rem = 3;
                        self.str_utf8_min = 0x80;
                        self.str_utf8_max = 0x8F;
                        self.push_captured_byte(byte);
                        true
                    }
                    _ => false,
                }
            }
            StrMode::Escape => {
                if self.pending_high_surrogate {
                    if byte == b'u' {
                        self.str_mode = StrMode::Unicode(0, 0);
                        return true;
                    }
                    return false;
                }
                match byte {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        self.str_mode = StrMode::Normal;
                        true
                    }
                    b'u' => {
                        self.str_mode = StrMode::Unicode(0, 0);
                        true
                    }
                    _ => false,
                }
            }
            StrMode::Unicode(digits, acc) => {
                let nibble = match byte {
                    b'0'..=b'9' => (byte - b'0') as u16,
                    b'a'..=b'f' => (byte - b'a' + 10) as u16,
                    b'A'..=b'F' => (byte - b'A' + 10) as u16,
                    _ => return false,
                };
                let next_acc = (acc << 4) | nibble;
                let next_digits = digits + 1;
                if next_digits < 4 {
                    self.str_mode = StrMode::Unicode(next_digits, next_acc);
                    return true;
                }
                if self.pending_high_surrogate {
                    if !(0xDC00..=0xDFFF).contains(&next_acc) {
                        return false;
                    }
                    self.pending_high_surrogate = false;
                } else if (0xD800..=0xDBFF).contains(&next_acc) {
                    self.pending_high_surrogate = true;
                } else if (0xDC00..=0xDFFF).contains(&next_acc) {
                    return false;
                }
                self.str_mode = StrMode::Normal;
                true
            }
        }
    }
}

fn is_json_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn parse_records(bytes: &[u8], base: u64) -> (Vec<Value>, Vec<ByteSpan>, usize, Vec<ReadGap>) {
    let mut values = Vec::new();
    let mut spans = Vec::new();
    let mut gaps = Vec::new();
    let mut skipped = 0;
    let mut offset = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let span = ByteSpan {
            start: base + offset,
            end: base + offset + line.len() as u64,
        };
        offset += line.len() as u64;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(line) {
            Ok(value) => {
                values.push(value);
                spans.push(span);
            }
            Err(_) => {
                skipped += 1;
                gaps.push(ReadGap {
                    span,
                    reason: "malformed-record".to_owned(),
                });
            }
        }
    }
    (values, spans, skipped, gaps)
}

fn cursor_revision(cursor: &StrictCursor) -> String {
    format!(
        "stat:{}:{}:{}:{}:{}:{}:{}",
        cursor.device,
        cursor.inode,
        cursor.size,
        cursor.modified,
        cursor.nanos,
        cursor.changed,
        cursor.changed_nanos
    )
}

#[derive(Default)]
struct ReadProgress {
    pages_read: usize,
    bytes_read: usize,
    alignment_bytes: usize,
    skipped_records: usize,
    skipped_fragment_bytes: usize,
    reads: Vec<ReadEvidence>,
    content: ContentInventory,
    next_cursor: Option<String>,
}

fn visit_pages(
    backend: &dyn Backend,
    session: &Session,
    cursor: Option<&str>,
    bytes: usize,
    pages: usize,
    projection: PageProjection,
    mut visit: impl FnMut(Page),
) -> Result<ReadProgress> {
    let mut progress = ReadProgress {
        next_cursor: cursor.map(str::to_owned),
        ..ReadProgress::default()
    };
    for _ in 0..pages {
        let cursor = progress.next_cursor.as_deref();
        let page = match projection {
            PageProjection::Transcript => backend.history_page(session, cursor, bytes)?,
            PageProjection::Models => backend.metadata_page(session, cursor, bytes)?,
        };
        progress.pages_read += 1;
        progress.bytes_read += page.bytes_read;
        progress.alignment_bytes += page.alignment_bytes;
        progress.skipped_records += page.skipped_records;
        progress.skipped_fragment_bytes += page.skipped_fragment_bytes;
        progress.reads.push(page.read.clone());
        if let Some(content) = page.content.as_ref() {
            progress.content.merge(content);
        }
        progress.next_cursor = page.next_cursor.clone();
        visit(page);
        if progress.next_cursor.is_none() {
            break;
        }
    }
    Ok(progress)
}

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    /// Byte bounds of the page containing the match.
    pub page_start: u64,
    pub page_end: u64,
    /// Zero-based position within this page, not the full session.
    pub ordinal: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_ref: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    pub kind: TurnKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<chrono::DateTime<Utc>>,
    pub text: String,
    pub text_truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct Search {
    pub schema: &'static str,
    pub session: Session,
    pub pages_read: usize,
    pub bytes_read: usize,
    pub alignment_bytes: usize,
    pub skipped_records: usize,
    pub skipped_fragment_bytes: usize,
    pub reads: Vec<ReadEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentInventory>,
    pub matches: Vec<SearchMatch>,
    pub matches_truncated: bool,
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

pub fn search(
    selection: Selection<'_>,
    cursor: Option<&str>,
    bytes: usize,
    pages: usize,
    needle: &str,
) -> Result<Search> {
    search_with_backends(
        &backend::backends(),
        selection,
        cursor,
        bytes,
        pages,
        needle,
    )
}

/// Read history using only the supplied backends.
pub fn search_with_backends(
    backends: &[Box<dyn Backend>],

    selection: Selection<'_>,
    cursor: Option<&str>,
    bytes: usize,
    pages: usize,
    needle: &str,
) -> Result<Search> {
    if !(1..=MAX_PAGES).contains(&pages) {
        bail!("history search pages must be between 1 and {MAX_PAGES}");
    }
    if needle.is_empty() {
        bail!("history search text must not be empty");
    }
    let resolved = selection.resolve(backends)?;
    let backend = &backends[resolved.backend_index];
    let mut matches = Vec::new();
    let mut matches_truncated = false;
    let needle = needle.to_lowercase();
    let progress = visit_pages(
        backend.as_ref(),
        &resolved.session,
        cursor,
        bytes,
        pages,
        PageProjection::Transcript,
        |page| {
            for turn in page.turns {
                if turn.text.to_lowercase().contains(&needle) {
                    if matches.len() < MAX_RESULTS {
                        matches.push(SearchMatch {
                            page_start: page.start,
                            page_end: page.end,
                            ordinal: turn.ordinal,
                            record_ref: turn.record_ref,
                            native_id: turn.native_id,
                            kind: turn.kind,
                            ts: turn.ts,
                            text: turn.text.chars().take(EXCERPT_CHARS).collect(),
                            text_truncated: turn.text.chars().count() > EXCERPT_CHARS,
                        });
                    } else {
                        matches_truncated = true;
                    }
                }
            }
        },
    )?;
    let notes = resolved.diagnostics.latest_warnings(&resolved.session);
    Ok(Search {
        schema: HISTORY_SEARCH_SCHEMA,
        session: resolved.session,
        pages_read: progress.pages_read,
        bytes_read: progress.bytes_read,
        alignment_bytes: progress.alignment_bytes,
        skipped_records: progress.skipped_records,
        skipped_fragment_bytes: progress.skipped_fragment_bytes,
        reads: progress.reads,
        content: (!progress.content.is_empty()).then_some(progress.content),
        matches,
        matches_truncated,
        next_cursor: progress.next_cursor,
        notes,
    })
}

#[derive(Debug, Serialize)]
pub struct MetadataHistory {
    pub schema: &'static str,
    pub session: Session,
    pub pages_read: usize,
    pub bytes_read: usize,
    pub alignment_bytes: usize,
    pub skipped_records: usize,
    pub skipped_fragment_bytes: usize,
    pub reads: Vec<ReadEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentInventory>,
    pub observations: Vec<ModelObservation>,
    pub observations_truncated: bool,
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Recorded model observations in reverse record order, without asserting a current model.
pub fn metadata(
    selection: Selection<'_>,
    cursor: Option<&str>,
    bytes: usize,
    pages: usize,
) -> Result<MetadataHistory> {
    metadata_with_backends(&backend::backends(), selection, cursor, bytes, pages)
}

/// Read history using only the supplied backends.
pub fn metadata_with_backends(
    backends: &[Box<dyn Backend>],

    selection: Selection<'_>,
    cursor: Option<&str>,
    bytes: usize,
    pages: usize,
) -> Result<MetadataHistory> {
    if !(1..=MAX_PAGES).contains(&pages) {
        bail!("metadata pages must be between 1 and {MAX_PAGES}");
    }
    let resolved = selection.resolve(backends)?;
    let backend = &backends[resolved.backend_index];
    let mut observations = Vec::new();
    let mut observations_truncated = false;
    let progress = visit_pages(
        backend.as_ref(),
        &resolved.session,
        cursor,
        bytes,
        pages,
        PageProjection::Models,
        |page| {
            for observation in page.models.into_iter().rev() {
                if observations.len() < MAX_RESULTS {
                    observations.push(observation);
                } else {
                    observations_truncated = true;
                }
            }
        },
    )?;
    let notes = resolved.diagnostics.latest_warnings(&resolved.session);
    Ok(MetadataHistory {
        schema: METADATA_HISTORY_SCHEMA,
        session: resolved.session,
        pages_read: progress.pages_read,
        bytes_read: progress.bytes_read,
        alignment_bytes: progress.alignment_bytes,
        skipped_records: progress.skipped_records,
        skipped_fragment_bytes: progress.skipped_fragment_bytes,
        reads: progress.reads,
        content: (!progress.content.is_empty()).then_some(progress.content),
        observations,
        observations_truncated,
        next_cursor: progress.next_cursor,
        notes,
    })
}

#[cfg(test)]
mod pinned_tests {
    use super::*;

    #[test]
    fn chunk_bounds_and_cursor_capacity() {
        assert_eq!(chunk_size(0, 1024).unwrap(), 1024);
        assert_eq!(chunk_size(MAX_PIN_BYTES, 1024).unwrap(), MAX_BYTES as u64);
        assert!(chunk_size(MAX_PIN_BYTES + 1, MAX_BYTES).is_err());
        assert_eq!(chunk_span(2500, 1024, 2), ByteSpan { start: 0, end: 452 });
        let pin = Cursor::Pinned(PinnedCursor {
            session: "fixture-session".into(),
            store: "/fixtures/recording.jsonl".into(),
            device: 1,
            inode: 2,
            end: MAX_PIN_BYTES,
            chunk: MAX_BYTES as u64,
            digests: STANDARD.encode(vec![0u8; 256 * 32]),
            prefix_sha256: "0".repeat(64),
            revision: "stat:1:2:1073741824:0:0:0:0".into(),
            launch: Some(Launch::Interactive),
            next_end: MAX_PIN_BYTES,
            discard_suffix: false,
        });
        let encoded = serde_json::to_string(&pin).unwrap();
        eprintln!(
            "256-chunk cursor: {} bytes (limit {})",
            encoded.len(),
            MAX_CURSOR_BYTES
        );
        assert!(encoded.len() < MAX_CURSOR_BYTES);
    }

    fn codex_test_session(path: &Path) -> Session {
        Session {
            id: "00000000-0000-7000-8000-000000000001".to_owned(),
            source: crate::model::SourceDescriptor::installed("codex", path.display().to_string()),
            metadata: None,
            model: None,
            model_observation: None,
            model_selections: Vec::new(),
            launch: None,
            title: None,
            derived_title: None,
            derived_title_truncated: None,
            directory: None,
            started_at: None,
            last_activity_at: None,
            live: None,
            cost: None,
            tokens: None,
            accounting: None,
            start_uncertain: false,
            occurrence: None,
            usage_detail: None,
            list_price_estimate: None,
            t3: None,
        }
    }

    fn normalize_codex_models(
        values: &[Value],
        spans: &[ByteSpan],
        _revision: &str,
    ) -> (Vec<Turn>, Vec<ModelObservation>) {
        let models = values
            .iter()
            .zip(spans)
            .filter(|(value, _)| value["type"] == "turn_context")
            .filter_map(|(value, span)| {
                Some(ModelObservation {
                    model: Model {
                        id: value["payload"]["model"].as_str()?.to_owned(),
                        variant: value["payload"]["effort"].as_str().map(str::to_owned),
                    },
                    timestamp: None,
                    span: *span,
                })
            })
            .collect();
        (Vec::new(), models)
    }

    #[test]
    fn oversized_non_model_line_streams_cleanly_under_models_projection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex.jsonl");
        let meta = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"00000000-0000-7000-8000-000000000001\"}}\n";
        let turn_ctx =
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\",\"effort\":\"high\"}}\n";
        let huge_payload = "x".repeat(4096);
        let oversized = format!(
            "{{\"payload\":{{\"output\":\"{huge_payload}\\n\\uD83D\\uDE00\"}},\"type\":\"response_item\"}}\n"
        );
        let tail_event = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n";
        let full = format!("{meta}{turn_ctx}{oversized}{tail_event}");
        std::fs::write(&path, &full).unwrap();

        let session = codex_test_session(&path);
        let page0 = read_file(
            &session,
            "codex",
            &path,
            None,
            1024,
            PageProjection::Models,
            normalize_codex_models,
        )
        .unwrap();
        assert_eq!(page0.skipped_records, 0);
        assert_eq!(page0.skipped_fragment_bytes, 0);
        assert!(page0.models.is_empty());

        let page1 = read_file(
            &session,
            "codex",
            &path,
            page0.next_cursor.as_deref(),
            1024,
            PageProjection::Models,
            normalize_codex_models,
        )
        .unwrap();
        let expected_start = (meta.len() + turn_ctx.len()) as u64;
        let expected_end = expected_start + oversized.len() as u64;
        assert_eq!(page1.start, expected_start);
        assert_eq!(page1.end, expected_end);
        assert_eq!(page1.skipped_records, 0);
        assert_eq!(page1.skipped_fragment_bytes, 0);
        assert!(page1.read.gaps.is_empty(), "gaps: {:?}", page1.read.gaps);
        assert_eq!(
            page1.read.records,
            vec![ByteSpan {
                start: expected_start,
                end: expected_end,
            }]
        );

        let page2 = read_file(
            &session,
            "codex",
            &path,
            page1.next_cursor.as_deref(),
            1024,
            PageProjection::Models,
            normalize_codex_models,
        )
        .unwrap();
        assert_eq!(page2.models.len(), 1);
        assert_eq!(page2.models[0].model.id, "gpt-5.4");
        assert_eq!(page2.models[0].model.variant.as_deref(), Some("high"));
        assert_eq!(
            page2.models[0].span,
            ByteSpan {
                start: meta.len() as u64,
                end: (meta.len() + turn_ctx.len()) as u64,
            }
        );
        assert!(page2.next_cursor.is_none());
    }

    #[test]
    fn oversized_transcript_or_model_or_malformed_lines_emit_explicit_fragment_gap() {
        let dir = tempfile::tempdir().unwrap();
        let meta = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"00000000-0000-7000-8000-000000000001\"}}\n";
        let pad = "a".repeat(3000);

        // 1. Transcript projection always emits oversized-record-fragment.
        let tx_path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &tx_path,
            format!("{meta}{{\"type\":\"response_item\",\"payload\":\"{pad}\"}}\n"),
        )
        .unwrap();
        let tx_page = read_file(
            &codex_test_session(&tx_path),
            "codex",
            &tx_path,
            None,
            1024,
            PageProjection::Transcript,
            normalize_codex_models,
        )
        .unwrap();
        assert_eq!(tx_page.skipped_fragment_bytes, 1024);
        assert_eq!(tx_page.read.gaps.len(), 1);
        assert_eq!(tx_page.read.gaps[0].reason, "oversized-record-fragment");
        assert_eq!(
            tx_page.read.gaps[0].span,
            ByteSpan {
                start: tx_page.start,
                end: tx_page.end,
            }
        );

        // 2. Models projection fails closed on oversized turn_context, session_meta,
        //    duplicate type key, escaped type key, and malformed/truncated JSON.
        for (name, bad_line) in [
            (
                "oversized-turn-context.jsonl",
                format!("{{\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-5.4\",\"pad\":\"{pad}\"}}}}\n"),
            ),
            (
                "oversized-session-meta.jsonl",
                format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"00000000-0000-7000-8000-000000000001\",\"pad\":\"{pad}\"}}}}\n"),
            ),
            (
                "duplicate-type.jsonl",
                format!("{{\"type\":\"response_item\",\"pad\":\"{pad}\",\"type\":\"turn_context\"}}\n"),
            ),
            (
                "escaped-type-key.jsonl",
                format!("{{\"\\u0074ype\":\"response_item\",\"pad\":\"{pad}\"}}\n"),
            ),
            (
                "truncated-json.jsonl",
                format!("{{\"type\":\"response_item\",\"pad\":\"{pad}\"\n"),
            ),
            (
                "lone-surrogate.jsonl",
                format!("{{\"type\":\"response_item\",\"pad\":\"{pad}\\uD800\"}}\n"),
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("{meta}{bad_line}")).unwrap();
            let page = read_file(
                &codex_test_session(&path),
                "codex",
                &path,
                None,
                1024,
                PageProjection::Models,
                normalize_codex_models,
            )
            .unwrap();
            assert_eq!(page.skipped_fragment_bytes, 1024, "case {name}");
            assert_eq!(page.read.gaps.len(), 1, "case {name}");
            assert_eq!(
                page.read.gaps[0].reason, "oversized-record-fragment",
                "case {name}"
            );
        }
    }
}
