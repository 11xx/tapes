//! Streaming JSON/JSONL record scanner and occurrence builder for explicit inputs.

use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::{
    ByteSpan, ReadEvidence, ReadRange, ReadRangeKind, RecordRef, ScopeAuthority, Session,
    SourceDescriptor, SourceLocation, SourceScope,
};

use super::budget::Budget;
use super::normalize::{detect_format_with_hint, normalize_value};
use super::{
    sha256_hex, InputFormat, InputOccurrence, InputOptions, NormalizedRecord, MAX_DEPTH,
    MISSING_NATIVE_ID,
};

struct Scanner<'a, R> {
    reader: R,
    budget: &'a Budget,
    buffer: [u8; 64 * 1024],
    position: usize,
    length: usize,
    offset: u64,
    pending: Option<u8>,
    object_digest: Option<Sha256>,
    digest_position: usize,
}

impl<'a, R: Read> Scanner<'a, R> {
    fn new(reader: R, budget: &'a Budget) -> Self {
        Self {
            reader,
            budget,
            buffer: [0; 64 * 1024],
            position: 0,
            length: 0,
            offset: 0,
            pending: None,
            object_digest: None,
            digest_position: 0,
        }
    }

    fn byte(&mut self) -> io::Result<Option<u8>> {
        if let Some(byte) = self.pending.take() {
            self.offset += 1;
            return Ok(Some(byte));
        }
        if self.position == self.length {
            self.hash_object_buffer();
            let remaining = self.budget.remaining_decoded();
            if remaining == 0 {
                self.budget.decoded_blocked.set(true);
                return Err(io::Error::other("input decoded-byte budget exhausted"));
            }
            let read_size = self
                .buffer
                .len()
                .min(remaining.min(usize::MAX as u64) as usize);
            let read = self.reader.read(&mut self.buffer[..read_size])?;
            if read == 0 {
                return Ok(None);
            }
            self.budget.charge_decoded(read as u64)?;
            self.position = 0;
            self.length = read;
            self.digest_position = 0;
        }
        let byte = self.buffer[self.position];
        self.position += 1;
        self.offset += 1;
        Ok(Some(byte))
    }

    fn hash_object_buffer(&mut self) {
        if let Some(digest) = &mut self.object_digest {
            digest.update(&self.buffer[self.digest_position..self.position]);
        }
        self.digest_position = self.position;
    }

    fn non_whitespace(&mut self) -> io::Result<Option<(u8, u64)>> {
        loop {
            let start = self.offset;
            let Some(byte) = self.byte()? else {
                return Ok(None);
            };
            if !byte.is_ascii_whitespace() {
                return Ok(Some((byte, start)));
            }
        }
    }

    fn value(
        &mut self,
        first: u8,
        start: u64,
        max: u64,
        reason: &'static str,
    ) -> io::Result<Frame> {
        let mut depth = match first {
            b'{' | b'[' => 1usize,
            _ => 0,
        };
        let mut in_string = false;
        let mut escaped = false;
        let mut bytes = Vec::new();
        let mut oversized = max == 0;
        let mut oversized_reason = reason;
        if !oversized {
            bytes.push(first);
        }
        if depth == 0 {
            return Ok(Frame::Invalid {
                span: ByteSpan {
                    start,
                    end: self.offset,
                },
            });
        }
        while depth > 0 {
            let Some(byte) = self.byte()? else {
                return Ok(Frame::Incomplete {
                    span: ByteSpan {
                        start,
                        end: self.offset,
                    },
                });
            };
            if !oversized {
                if bytes.len() as u64 >= max {
                    oversized = true;
                    bytes.clear();
                } else {
                    bytes.push(byte);
                }
            }
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        oversized = true;
                        oversized_reason = "structural-depth-bound";
                        bytes.clear();
                    }
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let span = ByteSpan {
            start,
            end: self.offset,
        };
        if oversized {
            Ok(Frame::Oversized {
                span,
                reason: oversized_reason,
            })
        } else {
            Ok(Frame::Record { bytes, span })
        }
    }

    fn scalar(
        &mut self,
        first: u8,
        start: u64,
        max: u64,
        reason: &'static str,
    ) -> io::Result<Frame> {
        let mut bytes = Vec::new();
        let mut in_string = first == b'"';
        let mut escaped = false;
        let mut oversized = max == 0;
        if !oversized {
            bytes.push(first);
        }
        loop {
            let Some(byte) = self.byte()? else {
                let span = ByteSpan {
                    start,
                    end: self.offset,
                };
                return if oversized {
                    Ok(Frame::Oversized { span, reason })
                } else {
                    Ok(Frame::Record { bytes, span })
                };
            };
            if in_string {
                if !oversized {
                    if bytes.len() as u64 >= max {
                        oversized = true;
                        bytes.clear();
                    } else {
                        bytes.push(byte);
                    }
                }
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            if byte.is_ascii_whitespace() || matches!(byte, b',' | b'}' | b']') {
                self.offset = self.offset.saturating_sub(1);
                self.pending = Some(byte);
                let span = ByteSpan {
                    start,
                    end: self.offset,
                };
                return if oversized {
                    Ok(Frame::Oversized { span, reason })
                } else {
                    Ok(Frame::Record { bytes, span })
                };
            }
            if !oversized {
                if bytes.len() as u64 >= max {
                    oversized = true;
                    bytes.clear();
                } else {
                    bytes.push(byte);
                }
            }
        }
    }

    fn string(&mut self, _start: u64, max: usize) -> io::Result<String> {
        let mut raw = Vec::with_capacity(max.saturating_add(2));
        raw.push(b'"');
        let mut escaped = false;
        loop {
            let Some(byte) = self.byte()? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unterminated JSON object key",
                ));
            };
            if raw.len() >= max.saturating_add(2) {
                return Err(io::Error::other(
                    "JSON object key exceeds the structural bound",
                ));
            }
            raw.push(byte);
            if escaped {
                escaped = false;
                continue;
            }
            if byte == b'\\' {
                escaped = true;
                continue;
            }
            if byte == b'"' {
                let value = serde_json::from_slice::<String>(&raw).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid JSON object key: {error}"),
                    )
                })?;
                if value.len() > max {
                    return Err(io::Error::other(
                        "decoded JSON object key exceeds the structural bound",
                    ));
                }
                return Ok(value);
            }
        }
    }
}

enum Frame {
    Record {
        bytes: Vec<u8>,
        span: ByteSpan,
    },
    Oversized {
        span: ByteSpan,
        reason: &'static str,
    },
    Invalid {
        span: ByteSpan,
    },
    Incomplete {
        span: ByteSpan,
    },
}

#[allow(clippy::too_many_arguments)]
pub(super) fn scan_reader<R: Read>(
    reader: R,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: String,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    budget: &Budget,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    gaps: &mut Vec<crate::model::ReadGap>,
    stopped: &mut bool,
) -> Result<()> {
    let mut scanner = Scanner::new(reader, budget);
    let Some((first, start)) = scanner.non_whitespace()? else {
        return Ok(());
    };
    match first {
        b'[' => loop {
            let Some((byte, item_start)) = scanner.non_whitespace()? else {
                diagnostics.push(format!("{locator}: incomplete top-level array"));
                gaps.push(crate::model::ReadGap {
                    span: ByteSpan {
                        start: scanner.offset,
                        end: source_length,
                    },
                    reason: "incomplete-top-level-array".to_owned(),
                });
                *stopped = true;
                break;
            };
            if byte == b']' {
                break;
            }
            let (record_limit, record_reason) = retention_limit(options, budget);
            let frame = scanner.value(byte, item_start, record_limit, record_reason)?;
            match frame {
                Frame::Record { bytes, span } => {
                    *scanned += 1;
                    if !budget.reserve_resident(bytes.len() as u64) {
                        gaps.push(crate::model::ReadGap {
                            span,
                            reason: "resident-byte-bound".to_owned(),
                        });
                        diagnostics.push(format!(
                            "{locator}: skipped record at {}..{} because the aggregate resident-byte budget is exhausted",
                            span.start, span.end
                        ));
                    } else {
                        parse_record(
                            &bytes,
                            span,
                            locator,
                            member,
                            container,
                            source_length,
                            revision.clone(),
                            options,
                            mapping_hint,
                            occurrences,
                            diagnostics,
                            gaps,
                        )?;
                    }
                }
                Frame::Oversized { span, reason } => {
                    *scanned += 1;
                    gaps.push(crate::model::ReadGap {
                        span,
                        reason: reason.to_owned(),
                    });
                    diagnostics.push(format!(
                        "{locator}: skipped oversized record at {}..{}",
                        span.start, span.end
                    ));
                }
                Frame::Invalid { span } | Frame::Incomplete { span } => {
                    diagnostics.push(format!(
                        "{locator}: top-level array lost structural synchronization"
                    ));
                    gaps.push(crate::model::ReadGap {
                        span,
                        reason: "structural-synchronization".to_owned(),
                    });
                    *stopped = true;
                    break;
                }
            }
            let Some((separator, _)) = scanner.non_whitespace()? else {
                diagnostics.push(format!("{locator}: incomplete top-level array"));
                gaps.push(crate::model::ReadGap {
                    span: ByteSpan {
                        start: scanner.offset,
                        end: source_length,
                    },
                    reason: "incomplete-top-level-array".to_owned(),
                });
                *stopped = true;
                break;
            };
            if separator == b']' {
                break;
            }
            if separator != b',' {
                diagnostics.push(format!(
                    "{locator}: top-level array has an unexpected separator"
                ));
                gaps.push(crate::model::ReadGap {
                    span: ByteSpan {
                        start: scanner.offset.saturating_sub(1),
                        end: scanner.offset,
                    },
                    reason: "unexpected-array-separator".to_owned(),
                });
                *stopped = true;
                break;
            }
        },
        b'{' => {
            let complete = scan_root_object(
                &mut scanner,
                start,
                locator,
                member,
                container,
                source_length,
                &revision,
                options,
                mapping_hint,
                occurrences,
                diagnostics,
                scanned,
                gaps,
                stopped,
            )?;
            if complete {
                if scanner.offset >= source_length {
                    return Ok(());
                }
                while let Some((next, next_start)) = scanner.non_whitespace()? {
                    if next != b'{' {
                        diagnostics.push(format!(
                            "{locator}: unexpected trailing byte {next:?} at {next_start}"
                        ));
                        gaps.push(crate::model::ReadGap {
                            span: ByteSpan {
                                start: next_start,
                                end: scanner.offset,
                            },
                            reason: "unexpected-trailing-byte".to_owned(),
                        });
                        *stopped = true;
                        break;
                    }
                    if !scan_root_object(
                        &mut scanner,
                        next_start,
                        locator,
                        member,
                        container,
                        source_length,
                        &revision,
                        options,
                        mapping_hint,
                        occurrences,
                        diagnostics,
                        scanned,
                        gaps,
                        stopped,
                    )? {
                        break;
                    }
                }
            }
        }
        _ => {
            diagnostics.push(format!("{locator}: root must be a JSON array or object"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start,
                    end: scanner.offset,
                },
                reason: "unsupported-root".to_owned(),
            });
            *stopped = true;
        }
    }
    Ok(())
}

fn retention_limit(options: &InputOptions, _budget: &Budget) -> (u64, &'static str) {
    (options.record_bytes, "record-bytes-bound")
}

#[allow(clippy::too_many_arguments)]
fn scan_root_object<R: Read>(
    scanner: &mut Scanner<'_, R>,
    start: u64,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: &str,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    gaps: &mut Vec<crate::model::ReadGap>,
    stopped: &mut bool,
) -> Result<bool> {
    scanner.object_digest = Some(Sha256::new());
    scanner.object_digest.as_mut().unwrap().update(b"{");
    scanner.digest_position = scanner.position;
    let mut fields = serde_json::Map::new();
    let mut has_conversations = false;
    let mut field_bytes = 0u64;
    let mut field_gap = false;
    loop {
        let Some((first, key_start)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: incomplete top-level object"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset,
                    end: source_length,
                },
                reason: "incomplete-top-level-object".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if first == b'}' {
            break;
        }
        if first != b'"' {
            diagnostics.push(format!("{locator}: top-level object expected a quoted key"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: key_start,
                    end: scanner.offset,
                },
                reason: "invalid-top-level-object-key".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        }
        let key = scanner.string(key_start, 64 * 1024)?;
        let Some((colon, _)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: object key has no value"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: key_start,
                    end: scanner.offset,
                },
                reason: "incomplete-object-member".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if colon != b':' {
            diagnostics.push(format!("{locator}: top-level object expected a colon"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: key_start,
                    end: scanner.offset,
                },
                reason: "invalid-object-colon".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        }
        let Some((value_first, value_start)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: object key has no value"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: key_start,
                    end: scanner.offset,
                },
                reason: "incomplete-object-member".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if key == "conversations" && value_first == b'[' {
            has_conversations = true;
            if !scan_array_items(
                scanner,
                value_start,
                locator,
                member,
                container,
                source_length,
                revision,
                options,
                mapping_hint,
                occurrences,
                diagnostics,
                scanned,
                gaps,
                stopped,
            )? {
                return Ok(false);
            }
        } else {
            let (record_limit, record_reason) = retention_limit(options, scanner.budget);
            let frame = if matches!(value_first, b'{' | b'[') {
                scanner.value(value_first, value_start, record_limit, record_reason)?
            } else {
                scanner.scalar(value_first, value_start, record_limit, record_reason)?
            };
            match frame {
                Frame::Record { bytes, span } => {
                    field_bytes = field_bytes.saturating_add(bytes.len() as u64);
                    if field_bytes <= options.record_bytes {
                        if scanner.budget.reserve_resident(bytes.len() as u64) {
                            if let Ok(value) = serde_json::from_slice(&bytes) {
                                fields.insert(key, value);
                            } else {
                                diagnostics.push(format!("{locator}: malformed object member"));
                                field_gap = true;
                                gaps.push(crate::model::ReadGap {
                                    span,
                                    reason: "malformed-object-member".to_owned(),
                                });
                            }
                        } else {
                            diagnostics.push(format!(
                                "{locator}: aggregate resident-byte budget exhausted while retaining object member"
                            ));
                            field_gap = true;
                            gaps.push(crate::model::ReadGap {
                                span,
                                reason: "resident-byte-bound".to_owned(),
                            });
                        }
                    } else {
                        diagnostics.push(format!(
                            "{locator}: top-level object fields exceed --record-bytes"
                        ));
                        field_gap = true;
                        gaps.push(crate::model::ReadGap {
                            span,
                            reason: "record-bytes-bound".to_owned(),
                        });
                    }
                }
                Frame::Oversized { span, reason } => {
                    field_gap = true;
                    gaps.push(crate::model::ReadGap {
                        span,
                        reason: reason.to_owned(),
                    });
                    diagnostics.push(format!(
                        "{locator}: skipped oversized object member at {}..{}",
                        span.start, span.end
                    ));
                }
                Frame::Invalid { span } | Frame::Incomplete { span } => {
                    diagnostics.push(format!("{locator}: incomplete top-level object member"));
                    gaps.push(crate::model::ReadGap {
                        span,
                        reason: "structural-synchronization".to_owned(),
                    });
                    *stopped = true;
                    return Ok(false);
                }
            }
        }
        let Some((separator, _)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: incomplete top-level object"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset,
                    end: source_length,
                },
                reason: "incomplete-top-level-object".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if separator == b'}' {
            break;
        }
        if separator != b',' {
            diagnostics.push(format!(
                "{locator}: top-level object has an unexpected separator"
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset.saturating_sub(1),
                    end: scanner.offset,
                },
                reason: "unexpected-object-separator".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        }
    }
    scanner.hash_object_buffer();
    let digest = format!("{:x}", scanner.object_digest.take().unwrap().finalize());
    if has_conversations {
        return Ok(true);
    }
    if field_gap {
        *scanned += 1;
        return Ok(true);
    }
    let bytes = serde_json::to_vec(&Value::Object(fields))?;
    *scanned += 1;
    if scanner.offset - start > options.record_bytes || bytes.len() as u64 > options.record_bytes {
        diagnostics.push(format!(
            "{locator}: top-level object exceeds --record-bytes at {}..{}",
            start, scanner.offset
        ));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start,
                end: scanner.offset,
            },
            reason: "record-bytes-bound".to_owned(),
        });
        return Ok(true);
    }
    if !scanner.budget.reserve_resident(bytes.len() as u64) {
        diagnostics.push(format!(
            "{locator}: skipped top-level object because the aggregate resident-byte budget is exhausted"
        ));
        gaps.push(crate::model::ReadGap {
            span: ByteSpan {
                start,
                end: scanner.offset,
            },
            reason: "resident-byte-bound".to_owned(),
        });
        return Ok(true);
    }
    parse_record_spanning(
        &bytes,
        ByteSpan {
            start,
            end: scanner.offset,
        },
        &digest,
        locator,
        member,
        container,
        source_length,
        revision.to_owned(),
        options,
        mapping_hint,
        occurrences,
        diagnostics,
        gaps,
    )?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn scan_array_items<R: Read>(
    scanner: &mut Scanner<'_, R>,
    _start: u64,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: &str,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    scanned: &mut usize,
    gaps: &mut Vec<crate::model::ReadGap>,
    stopped: &mut bool,
) -> Result<bool> {
    loop {
        let Some((first, item_start)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: incomplete top-level array"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset,
                    end: source_length,
                },
                reason: "incomplete-top-level-array".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if first == b']' {
            return Ok(true);
        }
        let (record_limit, record_reason) = retention_limit(options, scanner.budget);
        let frame = scanner.value(first, item_start, record_limit, record_reason)?;
        match frame {
            Frame::Record { bytes, span } => {
                *scanned += 1;
                if !scanner.budget.reserve_resident(bytes.len() as u64) {
                    gaps.push(crate::model::ReadGap {
                        span,
                        reason: "resident-byte-bound".to_owned(),
                    });
                    diagnostics.push(format!(
                        "{locator}: skipped record at {}..{} because the aggregate resident-byte budget is exhausted",
                        span.start, span.end
                    ));
                } else {
                    parse_record(
                        &bytes,
                        span,
                        locator,
                        member,
                        container,
                        source_length,
                        revision.to_owned(),
                        options,
                        mapping_hint,
                        occurrences,
                        diagnostics,
                        gaps,
                    )?;
                }
            }
            Frame::Oversized { span, reason } => {
                *scanned += 1;
                gaps.push(crate::model::ReadGap {
                    span,
                    reason: reason.to_owned(),
                });
                diagnostics.push(format!(
                    "{locator}: skipped oversized record at {}..{}",
                    span.start, span.end
                ));
            }
            Frame::Invalid { span } | Frame::Incomplete { span } => {
                diagnostics.push(format!(
                    "{locator}: top-level array lost structural synchronization"
                ));
                gaps.push(crate::model::ReadGap {
                    span,
                    reason: "structural-synchronization".to_owned(),
                });
                *stopped = true;
                return Ok(false);
            }
        }
        let Some((separator, _)) = scanner.non_whitespace()? else {
            diagnostics.push(format!("{locator}: incomplete top-level array"));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset,
                    end: source_length,
                },
                reason: "incomplete-top-level-array".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        };
        if separator == b']' {
            return Ok(true);
        }
        if separator != b',' {
            diagnostics.push(format!(
                "{locator}: top-level array has an unexpected separator"
            ));
            gaps.push(crate::model::ReadGap {
                span: ByteSpan {
                    start: scanner.offset.saturating_sub(1),
                    end: scanner.offset,
                },
                reason: "unexpected-array-separator".to_owned(),
            });
            *stopped = true;
            return Ok(false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_record(
    bytes: &[u8],
    span: ByteSpan,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: String,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    let digest = sha256_hex(bytes);
    parse_record_spanning(
        bytes,
        span,
        &digest,
        locator,
        member,
        container,
        source_length,
        revision,
        options,
        mapping_hint,
        occurrences,
        diagnostics,
        gaps,
    )
}

/// Parse a record whose source bytes are the span `span` digesting to
/// `digest`; a conversation nested in the record shares both.
#[allow(clippy::too_many_arguments)]
fn parse_record_spanning(
    bytes: &[u8],
    span: ByteSpan,
    digest: &str,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: String,
    options: &InputOptions,
    mapping_hint: Option<InputFormat>,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
) -> Result<()> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => {
            diagnostics.push(format!(
                "{locator}: malformed record at {}..{}: {error}",
                span.start, span.end
            ));
            gaps.push(crate::model::ReadGap {
                span,
                reason: "malformed-record".to_owned(),
            });
            return Ok(());
        }
    };
    if let Some(conversations) = value.get("conversations").and_then(Value::as_array) {
        for conversation in conversations {
            let conversation = serde_json::to_vec(conversation)
                .context("serialize bounded conversation envelope member")?;
            parse_record_spanning(
                &conversation,
                span,
                digest,
                locator,
                member,
                container,
                source_length,
                revision.clone(),
                options,
                mapping_hint,
                occurrences,
                diagnostics,
                gaps,
            )?;
        }
        return Ok(());
    }
    let format = match options.format {
        InputFormat::Auto => detect_format_with_hint(&value, mapping_hint)?,
        declared => Some(declared),
    };
    let Some(format) = format else {
        diagnostics.push(format!(
            "{locator}: record shape is not a supported conversation export"
        ));
        gaps.push(crate::model::ReadGap {
            span,
            reason: "unsupported-record-shape".to_owned(),
        });
        return Ok(());
    };
    let Some(record) = normalize_value(&value, format)? else {
        gaps.push(crate::model::ReadGap {
            span,
            reason: "unsupported-record-shape".to_owned(),
        });
        return Ok(());
    };
    let (source_origin, representation, identified_producer) = match format {
        InputFormat::Openai => ("openai", "openai-conversation", Some("OpenAI export")),
        InputFormat::ChatgptExporter => (
            "openai",
            "chatgpt-exporter-conversation",
            Some("ChatGPT Exporter"),
        ),
        InputFormat::Perplexity => (
            "perplexity",
            "perplexity-conversation-export",
            Some("Perplexity export"),
        ),
        InputFormat::Cos => unreachable!("COS directories use their own bounded reader"),
        InputFormat::Auto => unreachable!(),
    };
    record_to_occurrence(
        record,
        format,
        source_origin,
        representation,
        identified_producer,
        span,
        digest,
        locator,
        member,
        container,
        source_length,
        revision,
        options,
        occurrences,
        diagnostics,
        gaps,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_to_occurrence(
    record: NormalizedRecord,
    format: InputFormat,
    source_origin: &'static str,
    representation: &'static str,
    identified_producer: Option<&'static str>,
    span: ByteSpan,
    digest: &str,
    locator: &str,
    member: Option<&str>,
    container: Option<&Path>,
    source_length: u64,
    revision: String,
    options: &InputOptions,
    occurrences: &mut Vec<InputOccurrence>,
    diagnostics: &mut Vec<String>,
    gaps: &mut Vec<crate::model::ReadGap>,
) {
    let NormalizedRecord {
        id,
        title,
        started_at,
        last_activity_at,
        directory,
        model,
        metadata,
        mut turns,
        mut artifacts,
        mut graph,
        mut notes,
    } = record;
    let ordinal = occurrences.len();
    let Some(id) = id else {
        diagnostics.push(format!(
            "{locator}: conversation record at {}..{} has no native conversation id",
            span.start, span.end
        ));
        gaps.push(crate::model::ReadGap {
            span,
            reason: MISSING_NATIVE_ID.to_owned(),
        });
        return;
    };
    let (producer, producer_authority) = if options.format == InputFormat::Auto {
        (None, None)
    } else {
        (identified_producer, Some(ScopeAuthority::Declared))
    };
    let scope = options.source_scope.clone().map(|value| SourceScope {
        value,
        authority: ScopeAuthority::Declared,
    });
    let (service, route) = match format {
        InputFormat::Openai => ("chatgpt", "openai-export"),
        InputFormat::ChatgptExporter => ("chatgpt", "chatgpt-exporter"),
        InputFormat::Perplexity => ("perplexity", "perplexity"),
        InputFormat::Cos => ("chatgpt", "cos"),
        InputFormat::Auto => unreachable!(),
    };
    let mut source = SourceDescriptor::supplied(
        source_origin,
        representation,
        producer,
        locator.to_owned(),
        scope,
    );
    source.service = Some(service.to_owned());
    source.route = Some(route.to_owned());
    source.producer_authority = producer_authority;
    source.location = Some(SourceLocation {
        locator: locator.to_owned(),
        native_path: None,
        member: member.map(str::to_owned),
        container: container.map(|path| path.display().to_string()),
    });
    let source_domain = format!("{source_origin}:{locator}:{}", member.unwrap_or("root"));
    for (turn_index, turn) in turns.iter_mut().enumerate() {
        let reference = RecordRef {
            domain: source_domain.clone(),
            revision: Some(revision.clone()),
            span: Some(span),
            native_id: turn.native_id.clone(),
            part_index: turn_index,
            content_part_index: None,
            pointer: turn
                .record_ref
                .as_ref()
                .and_then(|reference| reference.pointer.clone()),
        };
        turn.record_ref = Some(reference.clone());
        for (content_part_index, part) in turn.parts.iter_mut().enumerate() {
            part.set_record_ref_part(reference.clone(), content_part_index);
        }
    }
    if let Some(graph) = graph.as_mut() {
        for (node_index, node) in graph.nodes.iter_mut().enumerate() {
            let Some(message) = node.message.as_mut() else {
                continue;
            };
            let reference = RecordRef {
                domain: source_domain.clone(),
                revision: Some(revision.clone()),
                span: Some(span),
                native_id: message.native_id.clone(),
                part_index: node_index,
                content_part_index: None,
                pointer: message
                    .record_ref
                    .as_ref()
                    .and_then(|reference| reference.pointer.clone()),
            };
            message.record_ref = Some(reference.clone());
            for (content_part_index, part) in message.parts.iter_mut().enumerate() {
                part.set_record_ref_part(reference.clone(), content_part_index);
            }
        }
    }
    for (artifact_index, artifact) in artifacts.iter_mut().enumerate() {
        let existing_pointer = artifact
            .source
            .as_ref()
            .and_then(|reference| reference.pointer.clone());
        let existing_native_id = artifact
            .source
            .as_ref()
            .and_then(|reference| reference.native_id.clone());
        artifact.source = Some(RecordRef {
            domain: source_domain.clone(),
            revision: Some(revision.clone()),
            span: Some(span),
            native_id: existing_native_id,
            part_index: artifact_index,
            content_part_index: None,
            pointer: existing_pointer,
        });
    }
    let session = Session {
        id,
        occurrence: None,
        source,
        metadata,
        model,
        model_observation: None,
        model_selections: Vec::new(),
        launch: None,
        title,
        derived_title: None,
        derived_title_truncated: None,
        directory,
        started_at,
        last_activity_at,
        live: None,
        cost: None,
        tokens: None,
        accounting: None,
        start_uncertain: false,
        usage_detail: None,
        list_price_estimate: None,
        t3: None,
    };
    if turns.is_empty() {
        notes.push("the selected source record has no readable canonical branch".to_owned());
    }
    let evidence = ReadEvidence {
        source_length,
        configured_bound: options.record_bytes,
        coordinate_domain: "supplied-occurrence".to_owned(),
        source_revision: Some(revision.clone()),
        source_prefix_digest: None,
        source_prefix_sha256: None,
        producer: producer.map(str::to_owned),
        projection: crate::model::SESSION_SCHEMA.to_owned(),
        projection_options: vec![format!("format={}", format.name())],
        observed_at: Utc::now(),
        ranges: vec![ReadRange {
            kind: ReadRangeKind::Tail,
            span,
        }],
        records: vec![span],
        context_records: Vec::new(),
        gaps: Vec::new(),
        unmapped: None,
        record_sha256: vec![digest.to_owned()],
        reader: Some(crate::reader::identity()),
    };
    occurrences.push(InputOccurrence {
        session,
        turns,
        artifacts,
        graph,
        evidence,
        terminal: None,
        trailing_record: None,
        notes,
        format: format.name().to_owned(),
        member: member.unwrap_or("root").to_owned(),
        ordinal,
        collection_gaps: 0,
    });
}
