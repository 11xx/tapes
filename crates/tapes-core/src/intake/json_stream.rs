//! Streaming JSON parser with exact byte-span tracking, O(1)-memory `data:` URI
//! and >1 MiB string lifting, and lossless shard decomposition.
//!
//! All `ByteSpan` values stored inside a parsed `JsonNode` are relative to the
//! start of that record object (byte 0 is the opening `{`), so consumers can
//! decode verbatim strings and lifted binary payloads directly from the
//! retained per-conversation object bytes.

use std::collections::VecDeque;
use std::io::{self, Read};

use anyhow::{bail, Result};
use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::intake::wire::LIFT_STRING_BYTES;
use crate::model::ByteSpan;

/// Maximum JSON nesting depth accepted during streaming parse. Deeper inputs
/// return a structured parse error without overflowing the stack.
pub const MAX_PARSE_DEPTH: usize = 256;

/// Maximum inline byte buffer kept in memory for a single streamed record
/// before falling back to a caller-supplied seek/re-read stream.
pub const INLINE_RECORD_BUFFER_LIMIT: usize = 4 * 1024 * 1024;

/// Maximum bytes buffered in memory for a single inter-record separator piece.
pub const MAX_SEPARATOR_BYTES: usize = 1024 * 1024;

/// Maximum prefix length (in UTF-8 bytes) retained for a lifted string.
const LIFTED_PREFIX_BYTES: usize = 256;

/// Rolling lookback window (in decoded bytes) used to recognize a `data:` URI
/// header immediately before `,` inside a prose string.
const DATA_URI_LOOKBACK_BYTES: usize = 160;

/// Escape one key segment for an RFC 6901 JSON Pointer (`~` -> `~0`, `/` -> `~1`).
pub fn escape_pointer_segment(segment: &str) -> String {
    if !segment.contains('~') && !segment.contains('/') {
        return segment.to_owned();
    }
    segment.replace('~', "~0").replace('/', "~1")
}

/// Format lowercase hex SHA-256.
pub fn hex_sha256(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A parsed JSON value with exact object-relative byte spans and lifted strings.
#[derive(Clone, Debug)]
pub enum JsonNode {
    Null,
    Bool(bool),
    Number(String),
    String(PlainString),
    LiftedString(LiftedString),
    Array(Vec<JsonNode>),
    Object {
        entries: Vec<(String, JsonNode)>,
        raw_span: ByteSpan,
    },
}

/// A normal string (<= 1 MiB with no `data:` URIs) carrying both its decoded
/// value and exact object-relative raw JSON token span.
#[derive(Clone, Debug)]
pub struct PlainString {
    pub value: String,
    pub raw_span: ByteSpan,
    pub decoded_sha256: String,
    pub decoded_bytes: u64,
    pub decoded_chars: u64,
}

/// A string lifted out of the parsed JSON tree because it exceeded 1 MiB or
/// contained one or more `data:` URIs of any length.
#[derive(Clone, Debug)]
pub struct LiftedString {
    pub raw_span: ByteSpan,
    pub prefix: String,
    pub decoded_sha256: String,
    pub decoded_bytes: u64,
    pub decoded_chars: u64,
    pub exceeded_size_limit: bool,
    /// Present when the string was <= 1 MiB and had embedded `data:` URIs
    /// inside prose; each embedded URI is replaced with `\0DATA_URI_REF:{i}\0`.
    pub sanitized_text: Option<String>,
    pub data_uris: Vec<LiftedDataUri>,
}

/// Metadata and object-relative byte-span recipe for one `data:` URI lifted
/// during streaming JSON string scanning.
#[derive(Clone, Debug)]
pub struct LiftedDataUri {
    pub media_type: String,
    pub encoding: String,
    pub uri_span: ByteSpan,
    pub payload_span: ByteSpan,
    pub decoded_sha256: String,
    pub decoded_bytes: u64,
    pub is_whole_string: bool,
}

impl JsonNode {
    pub fn as_object_entries(&self) -> Option<&[(String, JsonNode)]> {
        match self {
            Self::Object { entries, .. } => Some(entries),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonNode> {
        self.as_object_entries()?
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn as_array(&self) -> Option<&[JsonNode]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(&s.value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(raw) => raw.parse::<f64>().ok(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(raw) => raw.parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(raw) => raw.parse::<u64>().ok(),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object { .. })
    }

    pub fn raw_span(&self) -> Option<ByteSpan> {
        match self {
            Self::String(s) => Some(s.raw_span),
            Self::LiftedString(s) => Some(s.raw_span),
            Self::Object { raw_span, .. } => Some(*raw_span),
            _ => None,
        }
    }

    /// Convert to a bounded `serde_json::Value` where lifted strings become
    /// compact summaries rather than re-materializing huge blobs.
    pub fn to_bounded_value(&self) -> serde_json::Value {
        use serde_json::{Map, Number, Value};
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Number(raw) => {
                if let Ok(u) = raw.parse::<u64>() {
                    Value::Number(Number::from(u))
                } else if let Ok(i) = raw.parse::<i64>() {
                    Value::Number(Number::from(i))
                } else if let Ok(f) = raw.parse::<f64>() {
                    Number::from_f64(f).map_or(Value::Null, Value::Number)
                } else {
                    Value::Null
                }
            }
            Self::String(s) => Value::String(s.value.clone()),
            Self::LiftedString(s) => {
                if let Some(sanitized) = &s.sanitized_text {
                    Value::String(sanitized.clone())
                } else {
                    Value::String(s.prefix.clone())
                }
            }
            Self::Array(items) => Value::Array(items.iter().map(Self::to_bounded_value).collect()),
            Self::Object { entries, .. } => {
                let mut map = Map::with_capacity(entries.len());
                for (k, v) in entries {
                    map.insert(k.clone(), v.to_bounded_value());
                }
                Value::Object(map)
            }
        }
    }
}

/// Shift every object-relative span inside `node` by subtracting `delta` so
/// a nested object promoted to its own standalone object starts at offset 0.
pub fn rebase_node_spans(node: &mut JsonNode, delta: u64) {
    match node {
        JsonNode::String(s) => {
            s.raw_span.start = s.raw_span.start.saturating_sub(delta);
            s.raw_span.end = s.raw_span.end.saturating_sub(delta);
        }
        JsonNode::LiftedString(s) => {
            s.raw_span.start = s.raw_span.start.saturating_sub(delta);
            s.raw_span.end = s.raw_span.end.saturating_sub(delta);
            for uri in &mut s.data_uris {
                uri.uri_span.start = uri.uri_span.start.saturating_sub(delta);
                uri.uri_span.end = uri.uri_span.end.saturating_sub(delta);
                uri.payload_span.start = uri.payload_span.start.saturating_sub(delta);
                uri.payload_span.end = uri.payload_span.end.saturating_sub(delta);
            }
        }
        JsonNode::Array(items) => {
            for item in items {
                rebase_node_spans(item, delta);
            }
        }
        JsonNode::Object { entries, raw_span } => {
            raw_span.start = raw_span.start.saturating_sub(delta);
            raw_span.end = raw_span.end.saturating_sub(delta);
            for (_, value) in entries {
                rebase_node_spans(value, delta);
            }
        }
        JsonNode::Null | JsonNode::Bool(_) | JsonNode::Number(_) => {}
    }
}

/// Byte budget that halted streaming before EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetKind {
    Scan,
    Decoded,
}

impl BudgetKind {
    pub fn gap_reason(self) -> &'static str {
        match self {
            Self::Scan => "scan-bytes-bound",
            Self::Decoded => "decoded-bytes-bound",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Scan => "input scan-bytes budget exhausted",
            Self::Decoded => "input decoded-bytes budget exhausted",
        }
    }
}

/// One piece yielded when streaming a JSON file or shard.
pub enum StreamPiece {
    /// Verbatim inter-record bytes (`[`, `,`, `]`, whitespace, wrapper prefix/suffix).
    Separator {
        span: ByteSpan,
        bytes: Vec<u8>,
        sha256: String,
    },
    /// One parsed conversation (or root) object with exact raw span and digest.
    Record {
        span: ByteSpan,
        /// Verbatim bytes when <= `INLINE_RECORD_BUFFER_LIMIT`; `None` for
        /// large records so the caller streams them from disk or ZIP without
        /// holding them in memory.
        inline_bytes: Option<Vec<u8>>,
        sha256: String,
        node: JsonNode,
    },
    /// A record skipped because it exceeded `--max-record-bytes`.
    SkippedOversized { span: ByteSpan, reason: String },
    /// Streaming halted cleanly because `--scan-bytes` or `--decoded-bytes` ran out.
    BudgetExhausted { span: ByteSpan, kind: BudgetKind },
    /// A record that could not be parsed cleanly.
    ParseError { span: ByteSpan, detail: String },
}

/// Summary returned after streaming a JSON member to EOF (or budget halt).
pub struct StreamMemberSummary {
    pub bytes: u64,
    pub sha256: String,
    pub decomposed: bool,
    pub complete: bool,
    pub budget_exhausted: Option<BudgetKind>,
    pub scan_remaining: Option<u64>,
    pub decoded_remaining: Option<u64>,
}

/// Budget limits for streaming intake.
#[derive(Clone, Copy, Debug)]
pub struct StreamLimits {
    pub max_record_bytes: Option<u64>,
    pub scan_remaining: Option<u64>,
    pub decoded_remaining: Option<u64>,
}

/// Parsed result for one standalone JSON value with updated remaining budgets.
pub struct SingleJsonSummary {
    pub node: JsonNode,
    pub bytes: u64,
    pub sha256: String,
    pub scan_remaining: Option<u64>,
    pub decoded_remaining: Option<u64>,
}

/// Outcome of parsing one standalone JSON file/member under intake bounds.
pub enum SingleJsonOutcome {
    Parsed(SingleJsonSummary),
    Oversized {
        bytes: u64,
        scan_remaining: Option<u64>,
        decoded_remaining: Option<u64>,
    },
    BudgetExhausted {
        bytes: u64,
        kind: BudgetKind,
        scan_remaining: Option<u64>,
        decoded_remaining: Option<u64>,
    },
    Malformed {
        bytes: u64,
        detail: String,
        scan_remaining: Option<u64>,
        decoded_remaining: Option<u64>,
    },
}

/// Low-level buffered reader tracking absolute offset, full-member SHA-256,
/// optional active record capture/hasher, and optional separator byte capture.
struct TrackedReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    offset: u64,
    member_hash_pos: usize,
    member_hasher: Sha256,
    record_active: bool,
    record_start: u64,
    record_hash_pos: usize,
    record_hasher: Sha256,
    record_bytes: u64,
    record_inline: Option<Vec<u8>>,
    separator_active: bool,
    separator_start: u64,
    separator_bytes: Vec<u8>,
    scan_remaining: Option<u64>,
    decoded_remaining: Option<u64>,
    budget_exhausted: Option<BudgetKind>,
}

impl<R: Read> TrackedReader<R> {
    fn new(inner: R, scan_remaining: Option<u64>, decoded_remaining: Option<u64>) -> Self {
        Self {
            inner,
            buf: vec![0u8; 64 * 1024],
            pos: 0,
            len: 0,
            offset: 0,
            member_hash_pos: 0,
            member_hasher: Sha256::new(),
            record_active: false,
            record_start: 0,
            record_hash_pos: 0,
            record_hasher: Sha256::new(),
            record_bytes: 0,
            record_inline: None,
            separator_active: false,
            separator_start: 0,
            separator_bytes: Vec::new(),
            scan_remaining,
            decoded_remaining,
            budget_exhausted: None,
        }
    }

    fn flush_hashes(&mut self) {
        if self.member_hash_pos < self.pos {
            self.member_hasher
                .update(&self.buf[self.member_hash_pos..self.pos]);
            self.member_hash_pos = self.pos;
        }
        if self.record_active && self.record_hash_pos < self.pos {
            self.record_hasher
                .update(&self.buf[self.record_hash_pos..self.pos]);
            self.record_hash_pos = self.pos;
        }
    }

    fn current_offset(&self) -> u64 {
        self.offset
    }

    fn rel_offset(&self) -> u64 {
        self.offset.saturating_sub(self.record_start)
    }

    fn start_separator(&mut self) {
        self.separator_active = true;
        self.separator_start = self.offset;
        self.separator_bytes.clear();
    }

    fn cancel_separator(&mut self) {
        self.separator_active = false;
        self.separator_bytes.clear();
    }

    fn finish_separator(&mut self) -> Option<(ByteSpan, Vec<u8>, String)> {
        self.separator_active = false;
        if self.separator_bytes.is_empty() {
            return None;
        }
        let span = ByteSpan {
            start: self.separator_start,
            end: self.offset,
        };
        let bytes = std::mem::take(&mut self.separator_bytes);
        let sha256 = hex_sha256(&Sha256::digest(&bytes));
        Some((span, bytes, sha256))
    }

    fn start_record(&mut self) {
        self.record_active = true;
        self.record_start = self.offset;
        self.record_hash_pos = self.pos;
        self.record_hasher = Sha256::new();
        self.record_bytes = 0;
        self.record_inline = Some(Vec::new());
    }

    fn finish_record(&mut self) -> (ByteSpan, Option<Vec<u8>>, String) {
        self.flush_hashes();
        self.record_active = false;
        let span = ByteSpan {
            start: self.record_start,
            end: self.offset,
        };
        let inline = self.record_inline.take();
        let sha256 = hex_sha256(&self.record_hasher.finalize_reset());
        (span, inline, sha256)
    }

    fn fill_buf(&mut self) -> io::Result<bool> {
        self.flush_hashes();
        if let Some(kind) = self.budget_exhausted {
            return Err(io::Error::other(kind.detail()));
        }
        let exhausted = if self.scan_remaining == Some(0) {
            Some(BudgetKind::Scan)
        } else if self.decoded_remaining == Some(0) {
            Some(BudgetKind::Decoded)
        } else {
            None
        };
        if let Some(kind) = exhausted {
            let mut probe = [0u8; 1];
            let n = self.inner.read(&mut probe)?;
            if n == 0 {
                self.pos = 0;
                self.len = 0;
                self.member_hash_pos = 0;
                self.record_hash_pos = 0;
                return Ok(false);
            }
            self.budget_exhausted = Some(kind);
            return Err(io::Error::other(kind.detail()));
        }
        let mut max_read = self.buf.len();
        if let Some(rem) = self.scan_remaining {
            max_read = max_read.min(rem.min(usize::MAX as u64) as usize);
        }
        if let Some(rem) = self.decoded_remaining {
            max_read = max_read.min(rem.min(usize::MAX as u64) as usize);
        }
        let n = self.inner.read(&mut self.buf[..max_read])?;
        self.pos = 0;
        self.len = n;
        self.member_hash_pos = 0;
        self.record_hash_pos = 0;
        if n == 0 {
            return Ok(false);
        }
        if let Some(rem) = &mut self.scan_remaining {
            *rem = rem.saturating_sub(n as u64);
        }
        if let Some(rem) = &mut self.decoded_remaining {
            *rem = rem.saturating_sub(n as u64);
        }
        Ok(true)
    }

    fn peek_byte(&mut self) -> io::Result<Option<u8>> {
        if self.pos == self.len && !self.fill_buf()? {
            return Ok(None);
        }
        Ok(Some(self.buf[self.pos]))
    }

    fn consume_byte(&mut self) -> io::Result<Option<u8>> {
        if self.pos == self.len && !self.fill_buf()? {
            return Ok(None);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        self.offset += 1;
        if self.record_active {
            self.record_bytes += 1;
            if let Some(inline) = &mut self.record_inline {
                if inline.len() < INLINE_RECORD_BUFFER_LIMIT {
                    inline.push(b);
                } else {
                    self.record_inline = None;
                }
            }
        }
        if self.separator_active && self.separator_bytes.len() < MAX_SEPARATOR_BYTES {
            self.separator_bytes.push(b);
        }
        Ok(Some(b))
    }

    fn skip_whitespace(&mut self) -> io::Result<Option<u8>> {
        loop {
            match self.peek_byte()? {
                Some(b) if b.is_ascii_whitespace() => {
                    let _ = self.consume_byte()?;
                }
                other => return Ok(other),
            }
        }
    }

    /// Consume the remaining bytes of the stream into `member_hasher` until EOF
    /// without buffering them into `separator_bytes`.
    fn drain_to_eof(&mut self) -> io::Result<()> {
        self.cancel_separator();
        if !self.record_active {
            loop {
                if self.pos < self.len {
                    self.offset += (self.len - self.pos) as u64;
                    self.pos = self.len;
                }
                if !self.fill_buf()? {
                    break;
                }
            }
            return Ok(());
        }
        while self.consume_byte()?.is_some() {}
        Ok(())
    }

    fn finish_member(mut self) -> (u64, String, Option<u64>, Option<u64>, Option<BudgetKind>) {
        self.flush_hashes();
        let sha256 = hex_sha256(&self.member_hasher.finalize_reset());
        (
            self.offset,
            sha256,
            self.scan_remaining,
            self.decoded_remaining,
            self.budget_exhausted,
        )
    }
}

fn flush_separator_if_full<R: Read, F>(r: &mut TrackedReader<R>, on_piece: &mut F) -> Result<()>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    if r.separator_active && r.separator_bytes.len() >= MAX_SEPARATOR_BYTES {
        if let Some((span, bytes, sha256)) = r.finish_separator() {
            on_piece(StreamPiece::Separator {
                span,
                bytes,
                sha256,
            })?;
        }
        r.start_separator();
    }
    Ok(())
}

fn skip_whitespace_chunked<R: Read, F>(
    r: &mut TrackedReader<R>,
    on_piece: &mut F,
) -> Result<Option<u8>>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    loop {
        match r.peek_byte()? {
            Some(b) if b.is_ascii_whitespace() => {
                flush_separator_if_full(r, on_piece)?;
                let _ = r.consume_byte()?;
            }
            other => return Ok(other),
        }
    }
}

fn finish_top_level_array_close<R: Read, F>(
    r: &mut TrackedReader<R>,
    on_piece: &mut F,
    complete: &mut bool,
) -> Result<()>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    flush_separator_if_full(r, on_piece)?;
    let _ = r.consume_byte()?; // ']'
    if let Some(trailing) = skip_whitespace_chunked(r, on_piece)? {
        *complete = false;
        let err_pos = r.current_offset();
        let _ = r.drain_to_eof();
        on_piece(StreamPiece::ParseError {
            span: ByteSpan {
                start: err_pos,
                end: r.current_offset(),
            },
            detail: format!("unexpected trailing byte 0x{trailing:02x} after top-level JSON array"),
        })?;
    } else if let Some((span, bytes, sha256)) = r.finish_separator() {
        on_piece(StreamPiece::Separator {
            span,
            bytes,
            sha256,
        })?;
    }
    Ok(())
}

/// Stream a JSON file or archive member (top-level array, single object,
/// Perplexity `{"conversations": [...]}` wrapper, or concatenated JSON objects)
/// into exact separator and record pieces in a single pass.
pub fn stream_json_member<R: Read, F>(
    reader: R,
    limits: StreamLimits,
    mut on_piece: F,
) -> Result<(StreamMemberSummary, Option<u64>)>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    let mut r = TrackedReader::new(reader, limits.scan_remaining, limits.decoded_remaining);
    let mut decomposed = false;
    let mut complete = true;
    let mut budget_emitted = false;

    let body_res = stream_json_member_body(
        &mut r,
        limits,
        &mut on_piece,
        &mut decomposed,
        &mut complete,
        &mut budget_emitted,
    );
    if let Err(err) = body_res {
        if let Some(kind) = r.budget_exhausted {
            if !budget_emitted {
                complete = false;
                r.cancel_separator();
                let pos = r.current_offset();
                on_piece(StreamPiece::BudgetExhausted {
                    span: ByteSpan {
                        start: pos,
                        end: pos,
                    },
                    kind,
                })?;
            } else {
                return Err(err);
            }
        } else {
            return Err(err);
        }
    }

    let (total_bytes, sha256, scan_rem, decoded_rem, budget_exhausted) = r.finish_member();
    Ok((
        StreamMemberSummary {
            bytes: total_bytes,
            sha256,
            decomposed,
            complete,
            budget_exhausted,
            scan_remaining: scan_rem,
            decoded_remaining: decoded_rem,
        },
        decoded_rem,
    ))
}

fn stream_json_member_body<R: Read, F>(
    r: &mut TrackedReader<R>,
    limits: StreamLimits,
    on_piece: &mut F,
    decomposed: &mut bool,
    complete: &mut bool,
    budget_emitted: &mut bool,
) -> Result<()>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    r.start_separator();
    let Some(first) = skip_whitespace_chunked(r, on_piece)? else {
        if let Some((span, bytes, sha256)) = r.finish_separator() {
            on_piece(StreamPiece::Separator {
                span,
                bytes,
                sha256,
            })?;
        }
        return Ok(());
    };

    match first {
        b'[' => {
            *decomposed = true;
            flush_separator_if_full(r, on_piece)?;
            let _ = r.consume_byte()?; // '['
            loop {
                let Some(next) = skip_whitespace_chunked(r, on_piece)? else {
                    if let Some((span, bytes, sha256)) = r.finish_separator() {
                        on_piece(StreamPiece::Separator {
                            span,
                            bytes,
                            sha256,
                        })?;
                    }
                    *complete = false;
                    on_piece(StreamPiece::ParseError {
                        span: ByteSpan {
                            start: r.current_offset(),
                            end: r.current_offset(),
                        },
                        detail: "incomplete top-level JSON array".to_owned(),
                    })?;
                    break;
                };
                if next == b']' {
                    finish_top_level_array_close(r, on_piece, complete)?;
                    break;
                }
                if let Some((span, bytes, sha256)) = r.finish_separator() {
                    on_piece(StreamPiece::Separator {
                        span,
                        bytes,
                        sha256,
                    })?;
                }
                let ok =
                    parse_one_stream_record(r, limits.max_record_bytes, on_piece, budget_emitted)?;
                if !ok {
                    *complete = false;
                    if r.budget_exhausted.is_none() {
                        let _ = r.drain_to_eof();
                    }
                    break;
                }
                r.start_separator();
                let Some(sep) = skip_whitespace_chunked(r, on_piece)? else {
                    if let Some((span, bytes, sha256)) = r.finish_separator() {
                        on_piece(StreamPiece::Separator {
                            span,
                            bytes,
                            sha256,
                        })?;
                    }
                    *complete = false;
                    on_piece(StreamPiece::ParseError {
                        span: ByteSpan {
                            start: r.current_offset(),
                            end: r.current_offset(),
                        },
                        detail: "incomplete top-level JSON array after element".to_owned(),
                    })?;
                    break;
                };
                if sep == b',' {
                    flush_separator_if_full(r, on_piece)?;
                    let _ = r.consume_byte()?;
                } else if sep == b']' {
                    finish_top_level_array_close(r, on_piece, complete)?;
                    break;
                } else {
                    *complete = false;
                    let err_pos = r.current_offset();
                    let _ = r.drain_to_eof();
                    on_piece(StreamPiece::ParseError {
                        span: ByteSpan {
                            start: err_pos,
                            end: r.current_offset(),
                        },
                        detail: format!("unexpected array separator byte 0x{sep:02x}"),
                    })?;
                    break;
                }
            }
        }
        b'{' => {
            if let Some((span, bytes, sha256)) = r.finish_separator() {
                *decomposed = true;
                on_piece(StreamPiece::Separator {
                    span,
                    bytes,
                    sha256,
                })?;
            }
            loop {
                let ok =
                    parse_one_stream_record(r, limits.max_record_bytes, on_piece, budget_emitted)?;
                if !ok {
                    *complete = false;
                    if r.budget_exhausted.is_none() {
                        let _ = r.drain_to_eof();
                    }
                    break;
                }
                r.start_separator();
                let Some(next) = skip_whitespace_chunked(r, on_piece)? else {
                    if let Some((span, bytes, sha256)) = r.finish_separator() {
                        *decomposed = true;
                        on_piece(StreamPiece::Separator {
                            span,
                            bytes,
                            sha256,
                        })?;
                    }
                    break;
                };
                if next == b'{' {
                    *decomposed = true;
                    if let Some((span, bytes, sha256)) = r.finish_separator() {
                        on_piece(StreamPiece::Separator {
                            span,
                            bytes,
                            sha256,
                        })?;
                    }
                } else {
                    *complete = false;
                    let err_pos = r.current_offset();
                    let _ = r.drain_to_eof();
                    on_piece(StreamPiece::ParseError {
                        span: ByteSpan {
                            start: err_pos,
                            end: r.current_offset(),
                        },
                        detail: format!("unexpected trailing byte 0x{next:02x}"),
                    })?;
                    break;
                }
            }
        }
        other => {
            *complete = false;
            let err_pos = r.current_offset();
            let _ = r.drain_to_eof();
            on_piece(StreamPiece::ParseError {
                span: ByteSpan {
                    start: err_pos,
                    end: r.current_offset(),
                },
                detail: format!("JSON root must be array or object, saw byte 0x{other:02x}"),
            })?;
        }
    }
    Ok(())
}

/// Parse one standalone JSON value (object/array/scalar) from a reader under
/// explicit record, scan, and decoded byte bounds.
pub fn parse_single_json_bounded<R: Read>(reader: R, limits: StreamLimits) -> SingleJsonOutcome {
    let mut r = TrackedReader::new(reader, limits.scan_remaining, limits.decoded_remaining);
    match r.skip_whitespace() {
        Ok(Some(_)) => {}
        Ok(None) => {
            let (bytes, _, scan_remaining, decoded_remaining, _) = r.finish_member();
            return SingleJsonOutcome::Malformed {
                bytes,
                detail: "empty JSON input".to_owned(),
                scan_remaining,
                decoded_remaining,
            };
        }
        Err(err) => {
            let (bytes, _, scan_remaining, decoded_remaining, exhausted) = r.finish_member();
            if let Some(kind) = exhausted {
                return SingleJsonOutcome::BudgetExhausted {
                    bytes,
                    kind,
                    scan_remaining,
                    decoded_remaining,
                };
            }
            return SingleJsonOutcome::Malformed {
                bytes,
                detail: format!("{err:#}"),
                scan_remaining,
                decoded_remaining,
            };
        }
    }
    r.start_record();
    let parsed = parse_value(&mut r, 0, limits.max_record_bytes);
    let _ = r.finish_record();
    match parsed {
        Ok(node) => match r.skip_whitespace() {
            Ok(None) => {
                let (bytes, sha256, scan_remaining, decoded_remaining, _) = r.finish_member();
                SingleJsonOutcome::Parsed(SingleJsonSummary {
                    node,
                    bytes,
                    sha256,
                    scan_remaining,
                    decoded_remaining,
                })
            }
            Ok(Some(trailing)) => {
                let (bytes, _, scan_remaining, decoded_remaining, _) = r.finish_member();
                SingleJsonOutcome::Malformed {
                    bytes,
                    detail: format!("unexpected trailing byte 0x{trailing:02x} after JSON value"),
                    scan_remaining,
                    decoded_remaining,
                }
            }
            Err(err) => {
                let (bytes, _, scan_remaining, decoded_remaining, exhausted) = r.finish_member();
                if let Some(kind) = exhausted {
                    SingleJsonOutcome::BudgetExhausted {
                        bytes,
                        kind,
                        scan_remaining,
                        decoded_remaining,
                    }
                } else {
                    SingleJsonOutcome::Malformed {
                        bytes,
                        detail: format!("{err:#}"),
                        scan_remaining,
                        decoded_remaining,
                    }
                }
            }
        },
        Err(err) => {
            let is_oversized = err.downcast_ref::<RecordAbort>().is_some();
            let (bytes, _, scan_remaining, decoded_remaining, exhausted) = r.finish_member();
            if let Some(kind) = exhausted {
                SingleJsonOutcome::BudgetExhausted {
                    bytes,
                    kind,
                    scan_remaining,
                    decoded_remaining,
                }
            } else if is_oversized {
                SingleJsonOutcome::Oversized {
                    bytes,
                    scan_remaining,
                    decoded_remaining,
                }
            } else {
                SingleJsonOutcome::Malformed {
                    bytes,
                    detail: format!("{err:#}"),
                    scan_remaining,
                    decoded_remaining,
                }
            }
        }
    }
}

/// Parse one standalone JSON value (object/array/scalar) from a reader with
/// byte-span tracking and string lifting.
pub fn parse_single_json<R: Read>(reader: R) -> Result<(JsonNode, u64, String)> {
    match parse_single_json_bounded(
        reader,
        StreamLimits {
            max_record_bytes: None,
            scan_remaining: None,
            decoded_remaining: None,
        },
    ) {
        SingleJsonOutcome::Parsed(s) => Ok((s.node, s.bytes, s.sha256)),
        SingleJsonOutcome::Oversized { .. } => bail!("JSON value exceeded record limit"),
        SingleJsonOutcome::BudgetExhausted { kind, .. } => bail!("{}", kind.detail()),
        SingleJsonOutcome::Malformed { detail, .. } => bail!("{detail}"),
    }
}

enum ParseOutcome {
    Parsed(JsonNode),
    Oversized,
    BudgetExhausted(BudgetKind),
    Malformed(String),
}

fn parse_one_stream_record<R: Read, F>(
    r: &mut TrackedReader<R>,
    max_record_bytes: Option<u64>,
    on_piece: &mut F,
    budget_emitted: &mut bool,
) -> Result<bool>
where
    F: FnMut(StreamPiece) -> Result<()>,
{
    r.start_record();
    let outcome = match parse_value(r, 0, max_record_bytes) {
        Ok(node) => ParseOutcome::Parsed(node),
        Err(err) => {
            if let Some(kind) = r.budget_exhausted {
                ParseOutcome::BudgetExhausted(kind)
            } else if let Some(RecordAbort::Oversized(state)) = err.downcast_ref::<RecordAbort>() {
                // Skip remaining bytes of the oversized JSON value so sibling
                // records in the same shard can still be read cleanly.
                match skip_rest_of_value(r, *state) {
                    Ok(()) => ParseOutcome::Oversized,
                    Err(skip_err) => {
                        if let Some(kind) = r.budget_exhausted {
                            ParseOutcome::BudgetExhausted(kind)
                        } else {
                            return Err(skip_err);
                        }
                    }
                }
            } else {
                ParseOutcome::Malformed(format!("{err:#}"))
            }
        }
    };
    let (span, inline_bytes, sha256) = r.finish_record();
    match outcome {
        ParseOutcome::Parsed(node) => {
            on_piece(StreamPiece::Record {
                span,
                inline_bytes,
                sha256,
                node,
            })?;
            Ok(true)
        }
        ParseOutcome::Oversized => {
            on_piece(StreamPiece::SkippedOversized {
                span,
                reason: "record-bytes-bound".to_owned(),
            })?;
            Ok(true)
        }
        ParseOutcome::BudgetExhausted(kind) => {
            *budget_emitted = true;
            on_piece(StreamPiece::BudgetExhausted { span, kind })?;
            Ok(false)
        }
        ParseOutcome::Malformed(detail) => {
            on_piece(StreamPiece::ParseError { span, detail })?;
            Ok(false)
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct OversizedState {
    depth: usize,
    in_string: bool,
    escaped: bool,
}

#[derive(Debug)]
enum RecordAbort {
    Oversized(OversizedState),
}

impl std::fmt::Display for RecordAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("record exceeds --max-record-bytes")
    }
}

impl std::error::Error for RecordAbort {}

fn check_record_limit<R: Read>(
    r: &TrackedReader<R>,
    max_record_bytes: Option<u64>,
    state: OversizedState,
) -> Result<()> {
    if let Some(limit) = max_record_bytes {
        if r.record_bytes > limit {
            return Err(anyhow::Error::new(RecordAbort::Oversized(state)));
        }
    }
    Ok(())
}

/// After an oversized record aborts mid-parse, scan syntactically to the end of
/// the enclosing top-level value so sibling records in the shard stay synchronized.
fn skip_rest_of_value<R: Read>(r: &mut TrackedReader<R>, mut state: OversizedState) -> Result<()> {
    if state.depth == 0 && !state.in_string {
        while let Some(b) = r.peek_byte()? {
            if b.is_ascii_whitespace() || matches!(b, b',' | b'}' | b']') {
                break;
            }
            let _ = r.consume_byte()?;
        }
        return Ok(());
    }
    while state.depth > 0 || state.in_string {
        let Some(b) = r.consume_byte()? else {
            break;
        };
        if state.in_string {
            if state.escaped {
                state.escaped = false;
            } else if b == b'\\' {
                state.escaped = true;
            } else if b == b'"' {
                state.in_string = false;
            }
            continue;
        }
        match b {
            b'"' => state.in_string = true,
            b'{' | b'[' => state.depth += 1,
            b'}' | b']' => state.depth = state.depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

fn parse_value<R: Read>(
    r: &mut TrackedReader<R>,
    depth: usize,
    max_record_bytes: Option<u64>,
) -> Result<JsonNode> {
    if depth > MAX_PARSE_DEPTH {
        bail!("JSON nesting depth exceeded {MAX_PARSE_DEPTH}");
    }
    let Some(byte) = r.skip_whitespace()? else {
        bail!("unexpected EOF while expecting JSON value");
    };
    check_record_limit(
        r,
        max_record_bytes,
        OversizedState {
            depth,
            in_string: false,
            escaped: false,
        },
    )?;
    match byte {
        b'{' => parse_object(r, depth, max_record_bytes),
        b'[' => parse_array(r, depth, max_record_bytes),
        b'"' => parse_string(r, depth, max_record_bytes),
        b't' => {
            expect_literal(r, b"true")?;
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: false,
                    escaped: false,
                },
            )?;
            Ok(JsonNode::Bool(true))
        }
        b'f' => {
            expect_literal(r, b"false")?;
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: false,
                    escaped: false,
                },
            )?;
            Ok(JsonNode::Bool(false))
        }
        b'n' => {
            expect_literal(r, b"null")?;
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: false,
                    escaped: false,
                },
            )?;
            Ok(JsonNode::Null)
        }
        b'-' | b'0'..=b'9' => parse_number(r, depth, max_record_bytes),
        other => bail!("unexpected byte 0x{other:02x} while expecting JSON value"),
    }
}

fn expect_literal<R: Read>(r: &mut TrackedReader<R>, expected: &[u8]) -> Result<()> {
    for &b in expected {
        let actual = r.consume_byte()?;
        if actual != Some(b) {
            bail!("invalid JSON literal");
        }
    }
    Ok(())
}

fn parse_number<R: Read>(
    r: &mut TrackedReader<R>,
    depth: usize,
    max_record_bytes: Option<u64>,
) -> Result<JsonNode> {
    let mut raw = String::new();
    while let Some(b) = r.peek_byte()? {
        if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
            let _ = r.consume_byte()?;
            if raw.len() < 128 {
                raw.push(b as char);
            }
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: false,
                    escaped: false,
                },
            )?;
        } else {
            break;
        }
    }
    if raw.is_empty() {
        bail!("empty JSON number");
    }
    Ok(JsonNode::Number(raw))
}

fn parse_array<R: Read>(
    r: &mut TrackedReader<R>,
    depth: usize,
    max_record_bytes: Option<u64>,
) -> Result<JsonNode> {
    let _ = r.consume_byte()?; // '['
    let mut items = Vec::new();
    let Some(first) = r.skip_whitespace()? else {
        bail!("unterminated JSON array");
    };
    if first == b']' {
        let _ = r.consume_byte()?;
        return Ok(JsonNode::Array(items));
    }
    loop {
        let item = parse_value(r, depth + 1, max_record_bytes)?;
        items.push(item);
        let Some(sep) = r.skip_whitespace()? else {
            bail!("unterminated JSON array");
        };
        match sep {
            b',' => {
                let _ = r.consume_byte()?;
            }
            b']' => {
                let _ = r.consume_byte()?;
                return Ok(JsonNode::Array(items));
            }
            other => bail!("unexpected byte 0x{other:02x} in JSON array"),
        }
    }
}

fn parse_object<R: Read>(
    r: &mut TrackedReader<R>,
    depth: usize,
    max_record_bytes: Option<u64>,
) -> Result<JsonNode> {
    let raw_start = r.rel_offset();
    let _ = r.consume_byte()?; // '{'
    let mut entries = Vec::new();
    let Some(first) = r.skip_whitespace()? else {
        bail!("unterminated JSON object");
    };
    if first == b'}' {
        let _ = r.consume_byte()?;
        let raw_end = r.rel_offset();
        return Ok(JsonNode::Object {
            entries,
            raw_span: ByteSpan {
                start: raw_start,
                end: raw_end,
            },
        });
    }
    loop {
        let Some(key_start) = r.skip_whitespace()? else {
            bail!("unterminated JSON object");
        };
        if key_start != b'"' {
            bail!("expected quoted JSON object key, saw 0x{key_start:02x}");
        }
        let key_node = parse_string(r, depth + 1, max_record_bytes)?;
        let key = match key_node {
            JsonNode::String(s) => s.value,
            JsonNode::LiftedString(s) => s.prefix,
            _ => unreachable!(),
        };
        let Some(colon) = r.skip_whitespace()? else {
            bail!("unterminated JSON object after key");
        };
        if colon != b':' {
            bail!("expected ':' after JSON object key");
        }
        let _ = r.consume_byte()?;
        let value = parse_value(r, depth + 1, max_record_bytes)?;
        entries.push((key, value));
        let Some(sep) = r.skip_whitespace()? else {
            bail!("unterminated JSON object");
        };
        match sep {
            b',' => {
                let _ = r.consume_byte()?;
            }
            b'}' => {
                let _ = r.consume_byte()?;
                let raw_end = r.rel_offset();
                return Ok(JsonNode::Object {
                    entries,
                    raw_span: ByteSpan {
                        start: raw_start,
                        end: raw_end,
                    },
                });
            }
            other => bail!("unexpected byte 0x{other:02x} in JSON object"),
        }
    }
}

/// Incremental base64 decoder hashing directly into SHA-256 with O(1) RAM.
struct StreamingBase64Hasher {
    quantum: [u8; 4],
    qlen: usize,
    hasher: Sha256,
    decoded_bytes: u64,
}

impl StreamingBase64Hasher {
    fn new() -> Self {
        Self {
            quantum: [0; 4],
            qlen: 0,
            hasher: Sha256::new(),
            decoded_bytes: 0,
        }
    }

    fn push_byte(&mut self, b: u8) {
        if b.is_ascii_whitespace() {
            return;
        }
        self.quantum[self.qlen] = b;
        self.qlen += 1;
        if self.qlen == 4 {
            self.flush_quantum();
        }
    }

    fn flush_quantum(&mut self) {
        if self.qlen == 0 {
            return;
        }
        let mut out = [0u8; 3];
        // Pad any short trailing quantum with '=' so URL-safe/unpadded base64 decodes cleanly.
        let mut padded = [b'='; 4];
        for (slot, &raw_byte) in padded.iter_mut().zip(self.quantum.iter()).take(self.qlen) {
            *slot = match raw_byte {
                b'-' => b'+',
                b'_' => b'/',
                other => other,
            };
        }
        if let Ok(n) = base64::engine::general_purpose::STANDARD.decode_slice(padded, &mut out) {
            self.hasher.update(&out[..n]);
            self.decoded_bytes += n as u64;
        }
        self.qlen = 0;
    }

    fn finish(mut self) -> (String, u64) {
        self.flush_quantum();
        (hex_sha256(&self.hasher.finalize()), self.decoded_bytes)
    }
}

/// Incremental percent-decoder hashing directly into SHA-256 with O(1) RAM.
struct StreamingPercentHasher {
    state: u8, // 0 = normal, 1 = saw '%', 2 = saw '%X'
    hi: u8,
    hi_byte: u8,
    hasher: Sha256,
    decoded_bytes: u64,
}

impl StreamingPercentHasher {
    fn new() -> Self {
        Self {
            state: 0,
            hi: 0,
            hi_byte: 0,
            hasher: Sha256::new(),
            decoded_bytes: 0,
        }
    }

    fn push_byte(&mut self, b: u8) {
        match self.state {
            0 => {
                if b == b'%' {
                    self.state = 1;
                } else {
                    self.hasher.update([b]);
                    self.decoded_bytes += 1;
                }
            }
            1 => {
                if let Some(nibble) = hex_nibble(b) {
                    self.hi = nibble;
                    self.hi_byte = b;
                    self.state = 2;
                } else if b == b'%' {
                    self.hasher.update(*b"%");
                    self.decoded_bytes += 1;
                    self.state = 1;
                } else {
                    self.hasher.update([b'%', b]);
                    self.decoded_bytes += 2;
                    self.state = 0;
                }
            }
            _ => {
                if let Some(lo) = hex_nibble(b) {
                    let byte = (self.hi << 4) | lo;
                    self.hasher.update([byte]);
                    self.decoded_bytes += 1;
                    self.state = 0;
                } else if b == b'%' {
                    self.hasher.update([b'%', self.hi_byte]);
                    self.decoded_bytes += 2;
                    self.state = 1;
                } else {
                    self.hasher.update([b'%', self.hi_byte, b]);
                    self.decoded_bytes += 3;
                    self.state = 0;
                }
            }
        }
    }

    fn finish(mut self) -> (String, u64) {
        match self.state {
            1 => {
                self.hasher.update(*b"%");
                self.decoded_bytes += 1;
            }
            2 => {
                self.hasher.update([b'%', self.hi_byte]);
                self.decoded_bytes += 2;
            }
            _ => {}
        }
        (hex_sha256(&self.hasher.finalize()), self.decoded_bytes)
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

enum ActiveDataUri {
    Base64 {
        media_type: String,
        uri_raw_start: u64,
        payload_raw_start: u64,
        starts_at_zero: bool,
        decoder: StreamingBase64Hasher,
    },
    UrlEncoded {
        media_type: String,
        uri_raw_start: u64,
        payload_raw_start: u64,
        starts_at_zero: bool,
        decoder: StreamingPercentHasher,
    },
}

impl ActiveDataUri {
    fn starts_at_zero(&self) -> bool {
        match self {
            Self::Base64 { starts_at_zero, .. } | Self::UrlEncoded { starts_at_zero, .. } => {
                *starts_at_zero
            }
        }
    }

    fn push_str(&mut self, s: &str) {
        for b in s.bytes() {
            match self {
                Self::Base64 { decoder, .. } => decoder.push_byte(b),
                Self::UrlEncoded { decoder, .. } => decoder.push_byte(b),
            }
        }
    }

    fn finish(self, payload_raw_end: u64, is_whole_string: bool) -> LiftedDataUri {
        match self {
            Self::Base64 {
                media_type,
                uri_raw_start,
                payload_raw_start,
                decoder,
                ..
            } => {
                let (decoded_sha256, decoded_bytes) = decoder.finish();
                LiftedDataUri {
                    media_type,
                    encoding: "base64".to_owned(),
                    uri_span: ByteSpan {
                        start: uri_raw_start,
                        end: payload_raw_end,
                    },
                    payload_span: ByteSpan {
                        start: payload_raw_start,
                        end: payload_raw_end,
                    },
                    decoded_sha256,
                    decoded_bytes,
                    is_whole_string,
                }
            }
            Self::UrlEncoded {
                media_type,
                uri_raw_start,
                payload_raw_start,
                decoder,
                ..
            } => {
                let (decoded_sha256, decoded_bytes) = decoder.finish();
                LiftedDataUri {
                    media_type,
                    encoding: "url-encoded".to_owned(),
                    uri_span: ByteSpan {
                        start: uri_raw_start,
                        end: payload_raw_end,
                    },
                    payload_span: ByteSpan {
                        start: payload_raw_start,
                        end: payload_raw_end,
                    },
                    decoded_sha256,
                    decoded_bytes,
                    is_whole_string,
                }
            }
        }
    }
}

/// Parse a JSON string token in O(1) memory for `data:` URIs and >1 MiB strings.
fn parse_string<R: Read>(
    r: &mut TrackedReader<R>,
    depth: usize,
    max_record_bytes: Option<u64>,
) -> Result<JsonNode> {
    let raw_start = r.rel_offset();
    let open = r.consume_byte()?;
    if open != Some(b'"') {
        bail!("expected opening quote for JSON string");
    }

    let mut decoded_hasher = Sha256::new();
    let mut decoded_bytes: u64 = 0;
    let mut decoded_chars: u64 = 0;
    let mut prefix = String::new();
    let mut buf = String::new();
    let mut exceeded_size_limit = false;
    let mut data_uris: Vec<LiftedDataUri> = Vec::new();
    let mut active_uri: Option<ActiveDataUri> = None;

    // Rolling window of recent decoded characters paired with their start raw
    // offset (object-relative) so we can identify `data:<mime>;base64,` right
    // when `,` is encountered.
    let mut window: VecDeque<(char, u64, u64)> = VecDeque::with_capacity(DATA_URI_LOOKBACK_BYTES);

    loop {
        let char_raw_start = r.rel_offset();
        let Some(byte) = r.consume_byte()? else {
            bail!("unterminated JSON string");
        };
        if byte == b'"' {
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: false,
                    escaped: false,
                },
            )?;
        } else {
            check_record_limit(
                r,
                max_record_bytes,
                OversizedState {
                    depth,
                    in_string: true,
                    escaped: byte == b'\\',
                },
            )?;
        }

        if byte == b'"' {
            let raw_end = r.rel_offset();
            if let Some(uri) = active_uri.take() {
                let payload_end = char_raw_start;
                let idx = data_uris.len();
                let is_whole = uri.starts_at_zero();
                data_uris.push(uri.finish(payload_end, is_whole));
                if !is_whole && !exceeded_size_limit {
                    buf.push_str(&format!("\0DATA_URI_REF:{idx}\0"));
                }
            }
            let decoded_sha256 = hex_sha256(&decoded_hasher.finalize());
            let raw_span = ByteSpan {
                start: raw_start,
                end: raw_end,
            };
            if exceeded_size_limit || !data_uris.is_empty() {
                let is_whole_uri = data_uris.len() == 1 && data_uris[0].is_whole_string;
                return Ok(JsonNode::LiftedString(LiftedString {
                    raw_span,
                    prefix,
                    decoded_sha256,
                    decoded_bytes,
                    decoded_chars,
                    exceeded_size_limit,
                    sanitized_text: (!exceeded_size_limit && !is_whole_uri).then_some(buf),
                    data_uris,
                }));
            }
            return Ok(JsonNode::String(PlainString {
                value: buf,
                raw_span,
                decoded_sha256,
                decoded_bytes,
                decoded_chars,
            }));
        }

        let decoded_char = if byte == b'\\' {
            decode_json_escape(r)?
        } else if byte < 0x80 {
            if byte < 0x20 {
                bail!("unescaped control byte 0x{byte:02x} in JSON string");
            }
            byte as char
        } else {
            decode_utf8_char(r, byte)?
        };
        let char_raw_end = r.rel_offset();

        let mut utf8_buf = [0u8; 4];
        let encoded = decoded_char.encode_utf8(&mut utf8_buf);
        let char_decoded_offset = decoded_bytes;
        decoded_hasher.update(encoded.as_bytes());
        decoded_bytes += encoded.len() as u64;
        decoded_chars += 1;
        if prefix.len() + encoded.len() <= LIFTED_PREFIX_BYTES {
            prefix.push_str(encoded);
        }

        // If we are inside an active `data:` URI payload, check for delimiter
        // (including URIs starting at offset 0 followed by whitespace/prose)
        // or stream directly into the URI hasher.
        if let Some(uri) = &mut active_uri {
            let terminates = decoded_char.is_whitespace()
                || matches!(decoded_char, ')' | ']' | '"' | '\'' | '<' | '>');
            if terminates {
                let finished = active_uri.take().unwrap().finish(char_raw_start, false);
                let idx = data_uris.len();
                data_uris.push(finished);
                if !exceeded_size_limit {
                    buf.push_str(&format!("\0DATA_URI_REF:{idx}\0"));
                }
                // Fall through to process `decoded_char` in normal mode.
            } else {
                uri.push_str(encoded);
                continue;
            }
        }

        if !exceeded_size_limit {
            if (buf.len() + encoded.len()) as u64 > LIFT_STRING_BYTES {
                exceeded_size_limit = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.push_str(encoded);
            }
        }

        if window.len() == DATA_URI_LOOKBACK_BYTES {
            window.pop_front();
        }
        window.push_back((decoded_char, char_raw_start, char_decoded_offset));

        if decoded_char == ',' {
            if let Some((media_type, is_base64, uri_raw_start, header_char_len, starts_at_zero)) =
                detect_data_uri_header(&window)
            {
                // Strip the `data:<header>,` text we just pushed into `buf` for
                // embedded URIs so sanitized text carries the placeholder instead.
                if !exceeded_size_limit {
                    let header_bytes: usize = window
                        .iter()
                        .skip(window.len() - header_char_len)
                        .map(|(c, _, _)| c.len_utf8())
                        .sum();
                    let new_len = buf.len().saturating_sub(header_bytes);
                    buf.truncate(new_len);
                }
                window.clear();
                active_uri = Some(if is_base64 {
                    ActiveDataUri::Base64 {
                        media_type,
                        uri_raw_start,
                        payload_raw_start: char_raw_end,
                        starts_at_zero,
                        decoder: StreamingBase64Hasher::new(),
                    }
                } else {
                    ActiveDataUri::UrlEncoded {
                        media_type,
                        uri_raw_start,
                        payload_raw_start: char_raw_end,
                        starts_at_zero,
                        decoder: StreamingPercentHasher::new(),
                    }
                });
            }
        }
    }
}

/// Check if the trailing characters in `window` (ending in `,`) form a valid
/// RFC 2397 `data:<mediatype>[;base64],` header.
fn detect_data_uri_header(
    window: &VecDeque<(char, u64, u64)>,
) -> Option<(String, bool, u64, usize, bool)> {
    let chars: Vec<(char, u64, u64)> = window.iter().copied().collect();
    if chars.last()?.0 != ',' {
        return None;
    }
    // Walk backwards from before `,` over valid header characters until `:`.
    let mut colon_idx = None;
    for i in (0..chars.len() - 1).rev() {
        let ch = chars[i].0;
        if ch == ':' {
            colon_idx = Some(i);
            break;
        }
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '/' | '+' | '-' | '.' | ';' | '=' | '_')) {
            return None;
        }
    }
    let colon = colon_idx?;
    if colon < 4 {
        return None;
    }
    let idx = colon - 4;
    if !(chars[idx].0.eq_ignore_ascii_case(&'d')
        && chars[idx + 1].0.eq_ignore_ascii_case(&'a')
        && chars[idx + 2].0.eq_ignore_ascii_case(&'t')
        && chars[idx + 3].0.eq_ignore_ascii_case(&'a'))
    {
        return None;
    }
    let boundary_ok = chars[idx].2 == 0
        || (idx > 0
            && matches!(
                chars[idx - 1].0,
                '(' | '[' | '"' | '\'' | '<' | '=' | ' ' | '\n' | '\r' | '\t'
            ));
    if !boundary_ok {
        return None;
    }
    let header: String = chars[idx + 5..chars.len() - 1]
        .iter()
        .map(|(c, _, _)| *c)
        .collect();
    let starts_at_zero = chars[idx].2 == 0;
    // Validate media type and parameters: must have `;base64` or a `type/subtype`
    // media type so prose like "data: foo, bar" is never mistaken for a data URI.
    let mut parts = header.split(';');
    let first = parts.next().unwrap_or("").trim();
    let mut is_base64 = false;
    for param in parts {
        let p = param.trim();
        if p.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        } else if !p.contains('=') {
            return None;
        }
    }
    if !is_base64 && !first.contains('/') {
        return None;
    }
    if !first.is_empty() {
        let (major, minor) = first.split_once('/')?;
        if major.is_empty()
            || minor.is_empty()
            || !major
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
            || !minor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
        {
            return None;
        }
    }
    let media_type = if first.is_empty() {
        "text/plain".to_owned()
    } else {
        first.to_ascii_lowercase()
    };
    Some((
        media_type,
        is_base64,
        chars[idx].1,
        chars.len() - idx,
        starts_at_zero,
    ))
}

fn decode_json_escape<R: Read>(r: &mut TrackedReader<R>) -> Result<char> {
    let Some(esc) = r.consume_byte()? else {
        bail!("unterminated JSON escape");
    };
    match esc {
        b'"' => Ok('"'),
        b'\\' => Ok('\\'),
        b'/' => Ok('/'),
        b'b' => Ok('\u{0008}'),
        b'f' => Ok('\u{000C}'),
        b'n' => Ok('\n'),
        b'r' => Ok('\r'),
        b't' => Ok('\t'),
        b'u' => {
            let first = read_hex_u16(r)?;
            if (0xD800..=0xDBFF).contains(&first) {
                let b1 = r.consume_byte()?;
                let b2 = r.consume_byte()?;
                if b1 != Some(b'\\') || b2 != Some(b'u') {
                    bail!("unpaired high UTF-16 surrogate in JSON string");
                }
                let second = read_hex_u16(r)?;
                if !(0xDC00..=0xDFFF).contains(&second) {
                    bail!("invalid low UTF-16 surrogate in JSON string");
                }
                let code = 0x10000 + (((first as u32 - 0xD800) << 10) | (second as u32 - 0xDC00));
                char::from_u32(code).ok_or_else(|| anyhow::anyhow!("invalid unicode scalar"))
            } else {
                char::from_u32(first as u32)
                    .ok_or_else(|| anyhow::anyhow!("invalid unicode escape \\u{first:04x}"))
            }
        }
        other => bail!("invalid JSON escape \\0x{other:02x}"),
    }
}

fn read_hex_u16<R: Read>(r: &mut TrackedReader<R>) -> Result<u16> {
    let mut value: u16 = 0;
    for _ in 0..4 {
        let Some(b) = r.consume_byte()? else {
            bail!("unterminated \\u escape in JSON string");
        };
        let nibble = hex_nibble(b).ok_or_else(|| anyhow::anyhow!("non-hex digit in \\u escape"))?;
        value = (value << 4) | nibble as u16;
    }
    Ok(value)
}

fn decode_utf8_char<R: Read>(r: &mut TrackedReader<R>, first: u8) -> Result<char> {
    let width = if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else if first & 0xF8 == 0xF0 {
        4
    } else {
        bail!("invalid UTF-8 lead byte 0x{first:02x}");
    };
    let mut bytes = [0u8; 4];
    bytes[0] = first;
    for slot in &mut bytes[1..width] {
        *slot = r
            .consume_byte()?
            .ok_or_else(|| anyhow::anyhow!("truncated UTF-8 sequence in JSON string"))?;
    }
    let s = std::str::from_utf8(&bytes[..width])
        .map_err(|err| anyhow::anyhow!("invalid UTF-8 in JSON string: {err}"))?;
    Ok(s.chars().next().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_decomposition_reconstructs_exact_bytes_and_sha256() {
        let raw = b"[\n  {\"id\":\"c1\",\"text\":\"hello\\nworld\"},\n  {\"id\":\"c2\",\"text\":\"\\uD83D\\uDE00\"}\n]\n";
        let expected_sha = hex_sha256(&Sha256::digest(raw));
        let mut reconstructed = Vec::new();
        let mut record_count = 0usize;
        let (summary, _) = stream_json_member(
            &raw[..],
            StreamLimits {
                max_record_bytes: None,
                scan_remaining: None,
                decoded_remaining: None,
            },
            |piece| {
                match piece {
                    StreamPiece::Separator { span, bytes, .. } => {
                        assert_eq!(reconstructed.len() as u64, span.start);
                        reconstructed.extend_from_slice(&bytes);
                        assert_eq!(reconstructed.len() as u64, span.end);
                    }
                    StreamPiece::Record {
                        span,
                        inline_bytes,
                        node,
                        ..
                    } => {
                        record_count += 1;
                        let bytes = inline_bytes.unwrap();
                        assert_eq!(reconstructed.len() as u64, span.start);
                        reconstructed.extend_from_slice(&bytes);
                        assert_eq!(reconstructed.len() as u64, span.end);
                        if record_count == 1 {
                            let text_node = node.get("text").unwrap();
                            let s = match text_node {
                                JsonNode::String(s) => s,
                                other => panic!("expected plain string, got {other:?}"),
                            };
                            assert_eq!(s.value, "hello\nworld");
                            let raw_slice =
                                &bytes[s.raw_span.start as usize..s.raw_span.end as usize];
                            assert_eq!(raw_slice, br#""hello\nworld""#);
                        } else {
                            assert_eq!(node.get("text").unwrap().as_str(), Some("\u{1F600}"));
                        }
                    }
                    other => panic!(
                        "unexpected piece: {}",
                        matches!(other, StreamPiece::ParseError { .. })
                    ),
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(record_count, 2);
        assert!(summary.decomposed);
        assert!(summary.complete);
        assert_eq!(summary.bytes, raw.len() as u64);
        assert_eq!(summary.sha256, expected_sha);
        assert_eq!(reconstructed, raw);
    }

    #[test]
    fn lifts_standalone_and_embedded_data_uris_with_exact_spans_and_digests() {
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        let expected_png_sha = hex_sha256(&Sha256::digest(png_bytes));
        let json = format!(
            "{{\"ptr\":\"data:image/png;base64,{b64}\",\"prose\":\"Look: ![img](data:image/png;base64,{b64}) done.\"}}"
        );
        let raw = json.as_bytes();
        let (node, _, _) = parse_single_json(raw).unwrap();

        let JsonNode::LiftedString(ptr) = node.get("ptr").unwrap() else {
            panic!("expected lifted ptr");
        };
        assert_eq!(ptr.data_uris.len(), 1);
        assert!(ptr.data_uris[0].is_whole_string);
        assert_eq!(ptr.data_uris[0].media_type, "image/png");
        assert_eq!(ptr.data_uris[0].encoding, "base64");
        assert_eq!(ptr.data_uris[0].decoded_sha256, expected_png_sha);
        assert_eq!(ptr.data_uris[0].decoded_bytes, png_bytes.len() as u64);
        let payload_slice = &raw[ptr.data_uris[0].payload_span.start as usize
            ..ptr.data_uris[0].payload_span.end as usize];
        assert_eq!(payload_slice, b64.as_bytes());

        let JsonNode::LiftedString(prose) = node.get("prose").unwrap() else {
            panic!("expected lifted prose");
        };
        assert_eq!(prose.data_uris.len(), 1);
        assert!(!prose.data_uris[0].is_whole_string);
        assert_eq!(prose.data_uris[0].decoded_sha256, expected_png_sha);
        assert_eq!(
            prose.sanitized_text.as_deref(),
            Some("Look: ![img](\0DATA_URI_REF:0\0) done.")
        );
        let embedded_payload = &raw[prose.data_uris[0].payload_span.start as usize
            ..prose.data_uris[0].payload_span.end as usize];
        assert_eq!(embedded_payload, b64.as_bytes());
    }

    #[test]
    fn lifts_strings_over_one_mib_without_retaining_full_body() {
        let big = "a".repeat(LIFT_STRING_BYTES as usize + 123);
        let expected_sha = hex_sha256(&Sha256::digest(big.as_bytes()));
        let json = format!("{{\"body\":\"{big}\"}}");
        let (node, _, _) = parse_single_json(json.as_bytes()).unwrap();
        let JsonNode::LiftedString(body) = node.get("body").unwrap() else {
            panic!("expected >1 MiB string to be lifted");
        };
        assert!(body.exceeded_size_limit);
        assert!(body.sanitized_text.is_none());
        assert_eq!(body.decoded_bytes, LIFT_STRING_BYTES + 123);
        assert_eq!(body.decoded_chars, LIFT_STRING_BYTES + 123);
        assert_eq!(body.decoded_sha256, expected_sha);
        assert_eq!(body.prefix.len(), LIFTED_PREFIX_BYTES);
    }

    #[test]
    fn rejects_non_whitespace_trailing_bytes_after_top_level_array() {
        for raw in [&b"[{\"id\":\"c1\"}] trailing"[..], &b"[] trailing"[..]] {
            let mut parse_errors = Vec::new();
            let (summary, _) = stream_json_member(
                raw,
                StreamLimits {
                    max_record_bytes: None,
                    scan_remaining: None,
                    decoded_remaining: None,
                },
                |piece| {
                    if let StreamPiece::ParseError { detail, .. } = piece {
                        parse_errors.push(detail);
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(!summary.complete);
            assert_eq!(parse_errors.len(), 1);
            assert!(parse_errors[0].contains("unexpected trailing byte"));
        }
    }

    #[test]
    fn classifies_decoded_budget_exhaustion_as_budget_not_malformed() {
        let raw = b"[{\"id\":\"c1\",\"text\":\"hello world\"}]";
        let mut parse_errors = 0usize;
        let mut budget_hits = Vec::new();
        let (summary, rem) = stream_json_member(
            &raw[..],
            StreamLimits {
                max_record_bytes: None,
                scan_remaining: None,
                decoded_remaining: Some(12),
            },
            |piece| {
                match piece {
                    StreamPiece::ParseError { .. } => parse_errors += 1,
                    StreamPiece::BudgetExhausted { kind, .. } => budget_hits.push(kind),
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(!summary.complete);
        assert_eq!(summary.budget_exhausted, Some(BudgetKind::Decoded));
        assert_eq!(rem, Some(0));
        assert_eq!(parse_errors, 0);
        assert_eq!(budget_hits, vec![BudgetKind::Decoded]);

        let (exact_summary, exact_rem) = stream_json_member(
            &raw[..],
            StreamLimits {
                max_record_bytes: None,
                scan_remaining: None,
                decoded_remaining: Some(raw.len() as u64),
            },
            |_| Ok(()),
        )
        .unwrap();
        assert!(exact_summary.complete);
        assert_eq!(exact_summary.budget_exhausted, None);
        assert_eq!(exact_rem, Some(0));
    }

    #[test]
    fn chunks_oversized_whitespace_separator_without_unbounded_buffer() {
        let mut raw = Vec::with_capacity(MAX_SEPARATOR_BYTES + 64);
        raw.push(b'[');
        raw.resize(1 + MAX_SEPARATOR_BYTES + 16, b' ');
        raw.extend_from_slice(br#"{"id":"c1"}]"#);

        let mut rebuilt = Vec::new();
        let mut sep_chunks = 0usize;
        let (summary, _) = stream_json_member(
            &raw[..],
            StreamLimits {
                max_record_bytes: None,
                scan_remaining: None,
                decoded_remaining: None,
            },
            |piece| {
                match piece {
                    StreamPiece::Separator { span, bytes, .. } => {
                        sep_chunks += 1;
                        assert!(bytes.len() <= MAX_SEPARATOR_BYTES);
                        assert_eq!(rebuilt.len() as u64, span.start);
                        rebuilt.extend_from_slice(&bytes);
                        assert_eq!(rebuilt.len() as u64, span.end);
                    }
                    StreamPiece::Record {
                        span, inline_bytes, ..
                    } => {
                        let bytes = inline_bytes.unwrap();
                        assert_eq!(rebuilt.len() as u64, span.start);
                        rebuilt.extend_from_slice(&bytes);
                        assert_eq!(rebuilt.len() as u64, span.end);
                    }
                    other => panic!(
                        "unexpected piece: {}",
                        matches!(other, StreamPiece::ParseError { .. })
                    ),
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(summary.complete);
        assert!(sep_chunks >= 3);
        assert_eq!(rebuilt, raw);
    }

    #[test]
    fn streaming_percent_hasher_preserves_hi_and_flushes_trailing_partial() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"%A", b"%A"),
            (b"%aZ", b"%aZ"),
            (b"%A%20", b"%A "),
            (b"%%20", b"% "),
            (b"hello%", b"hello%"),
        ];
        for (input, expected) in cases {
            let mut h = StreamingPercentHasher::new();
            for &b in *input {
                h.push_byte(b);
            }
            let (sha, len) = h.finish();
            assert_eq!(len, expected.len() as u64);
            assert_eq!(sha, hex_sha256(&Sha256::digest(expected)));
        }
    }

    #[test]
    fn data_uri_at_offset_zero_followed_by_prose_terminates_cleanly() {
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        let expected_sha = hex_sha256(&Sha256::digest(png_bytes));
        let json = format!("{{\"msg\":\"data:image/png;base64,{b64} followed by prose\"}}");
        let (node, _, _) = parse_single_json(json.as_bytes()).unwrap();
        let JsonNode::LiftedString(msg) = node.get("msg").unwrap() else {
            panic!("expected lifted string");
        };
        assert_eq!(msg.data_uris.len(), 1);
        assert!(!msg.data_uris[0].is_whole_string);
        assert_eq!(msg.data_uris[0].decoded_sha256, expected_sha);
        assert_eq!(
            msg.sanitized_text.as_deref(),
            Some("\0DATA_URI_REF:0\0 followed by prose")
        );
    }

    #[test]
    fn chunked_sha256_matches_direct_digest_across_buffer_boundaries() {
        let pad_a = "a".repeat(70 * 1024);
        let pad_b = "b".repeat(80 * 1024);
        let raw = format!(
            "[\n  {{\"id\":\"rec-1\",\"body\":\"{pad_a}\"}},\n  {{\"id\":\"rec-2\",\"body\":\"{pad_b}\"}}\n]\n"
        );
        let raw_bytes = raw.as_bytes();
        let expected_member_sha = hex_sha256(&Sha256::digest(raw_bytes));

        struct SmallChunkReader<'a> {
            data: &'a [u8],
            chunk: usize,
        }
        impl Read for SmallChunkReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.data.is_empty() {
                    return Ok(0);
                }
                let n = self.data.len().min(buf.len()).min(self.chunk);
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }

        for chunk in [1usize, 13, 4096, 65536] {
            let reader = SmallChunkReader {
                data: raw_bytes,
                chunk,
            };
            let mut record_count = 0usize;
            let (summary, _) = stream_json_member(
                reader,
                StreamLimits {
                    max_record_bytes: None,
                    scan_remaining: None,
                    decoded_remaining: None,
                },
                |piece| {
                    if let StreamPiece::Record { span, sha256, .. } = piece {
                        record_count += 1;
                        let slice = &raw_bytes[span.start as usize..span.end as usize];
                        assert_eq!(sha256, hex_sha256(&Sha256::digest(slice)));
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(summary.complete);
            assert_eq!(record_count, 2);
            assert_eq!(summary.bytes, raw_bytes.len() as u64);
            assert_eq!(summary.sha256, expected_member_sha);
        }
    }
}
