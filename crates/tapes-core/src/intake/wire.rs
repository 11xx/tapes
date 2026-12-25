//! Wire types and framing writer for `tapes-intake/1`.
//!
//! A `tapes-intake/1` stream is newline-delimited JSON interleaved with exact
//! length-prefixed raw byte frames: every `object` header line carries
//! `"bytes": N` and is immediately followed by `N` raw bytes and one `\n`.
//! No semantic fields belong in this contract.

use std::io::{self, Read, Write};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{ByteSpan, Model};
use crate::reader::ReaderIdentity;

pub const INTAKE_CONTRACT_V1: &str = "tapes-intake/1";
pub const INTAKE_DESCRIBE_SCHEMA: &str = "tapes-intake-describe/1";
pub const MESSAGE_CONTENT_DIGEST_VERSION: &str = "tapes-intake-message-content/1";

pub const PROFILE_OPENAI_MAPPING_V1: &str = "openai-mapping/1";
pub const PROFILE_CHATGPT_EXPORTER_V1: &str = "chatgpt-exporter/1";
pub const PROFILE_PERPLEXITY_V1: &str = "perplexity/1";
pub const PROFILE_COS_V1: &str = "cos/1";

/// Strings strictly longer than this threshold (and `data:` URIs of any length)
/// are lifted out of the parsed JSON tree during streaming intake.
pub const LIFT_STRING_BYTES: u64 = 1024 * 1024;

/// Supported projection profiles announced by `tapes intake --describe` and `open`.
pub fn supported_profiles() -> Vec<ProfileInfo> {
    vec![
        ProfileInfo {
            id: PROFILE_OPENAI_MAPPING_V1.to_owned(),
            service: "chatgpt".to_owned(),
            route: "openai-export".to_owned(),
            description: "Official OpenAI ChatGPT export mapping graph, sharded conversations, associated library reports, and container assets".to_owned(),
        },
        ProfileInfo {
            id: PROFILE_CHATGPT_EXPORTER_V1.to_owned(),
            service: "chatgpt".to_owned(),
            route: "chatgpt-exporter".to_owned(),
            description: "ChatGPT Exporter JSON, Markdown, and HTML exports with inline data URI lifting".to_owned(),
        },
        ProfileInfo {
            id: PROFILE_PERPLEXITY_V1.to_owned(),
            service: "perplexity".to_owned(),
            route: "perplexity".to_owned(),
            description: "Perplexity conversation exports".to_owned(),
        },
        ProfileInfo {
            id: PROFILE_COS_V1.to_owned(),
            service: "chatgpt".to_owned(),
            route: "cos".to_owned(),
            description: "Chat on Steroids multi-object session directories including observed messages, tool records, and native images".to_owned(),
        },
    ]
}

pub fn describe() -> IntakeDescribe {
    IntakeDescribe {
        schema: INTAKE_DESCRIBE_SCHEMA.to_owned(),
        reader: crate::reader::identity(),
        contracts: vec![INTAKE_CONTRACT_V1.to_owned()],
        profiles: supported_profiles(),
        features: FeatureFlags {
            zip: cfg!(feature = "zip"),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeDescribe {
    pub schema: String,
    pub reader: ReaderIdentity,
    pub contracts: Vec<String>,
    pub profiles: Vec<ProfileInfo>,
    pub features: FeatureFlags,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub id: String,
    pub service: String,
    pub route: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureFlags {
    pub zip: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenEvent {
    pub kind: String,
    pub contract: String,
    pub reader: ReaderIdentity,
    pub profiles: Vec<String>,
    pub bounds: IntakeBounds,
    pub options: IntakeStreamOptions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeBounds {
    pub max_record_bytes: Option<u64>,
    pub scan_bytes: Option<u64>,
    pub decoded_bytes: Option<u64>,
    pub lift_string_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeStreamOptions {
    pub input_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_scope: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerEvent {
    pub kind: String,
    pub container_id: String,
    pub supplied_name: String,
    pub container_kind: String,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub members: Vec<ContainerMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerMember {
    pub name: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compressed_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crc32: Option<u32>,
    pub role: String,
    pub disposition_hint: String,
    pub mixed_conversations: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectHeader {
    pub kind: String,
    pub object_id: String,
    pub container_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ByteSpan>,
    pub bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationEvent {
    pub kind: String,
    pub conversation_seq: u64,
    pub service: String,
    pub route: String,
    pub profile: String,
    pub native_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected_path: Vec<String>,
    pub object_ids: Vec<String>,
    pub coverage: ConversationCoverage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub gaps: Vec<ScopedGap>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationCoverage {
    pub complete_graph: bool,
    pub declared_kinds: Vec<String>,
    pub observation_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedGap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ByteSpan>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageEvent {
    pub kind: String,
    pub conversation_seq: u64,
    pub identity: MessageIdentity,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node_id: Option<String>,
    pub on_branch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_ordinal: Option<usize>,
    pub role: String,
    pub message_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    pub object_id: String,
    pub pointer: String,
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<IntakeToolInfo>,
    pub parts: Vec<MessagePart>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageIdentity {
    pub service: String,
    pub conversation: String,
    pub node: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartIdentity {
    pub service: String,
    pub conversation: String,
    pub node: String,
    pub part: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeToolInfo {
    pub event_kind: String,
    pub subtype: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePart {
    pub part_index: usize,
    pub part_identity: PartIdentity,
    pub kind: String,
    pub native_kind: String,
    pub object_id: String,
    pub pointer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_span: Option<ByteSpan>,
    pub derived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_chars: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lifted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEvent {
    pub kind: String,
    pub asset_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_file_id: Option<String>,
    pub asset_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_bytes: Option<u64>,
    pub location: AssetLocation,
    pub association: AssetAssociation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AssetLocation {
    Object {
        object_id: String,
        container_id: String,
        member: String,
    },
    InlineDataUri {
        object_id: String,
        pointer: String,
        uri_span: ByteSpan,
        payload_span: ByteSpan,
        encoding: String,
    },
    ReferenceOnly {
        object_id: String,
        pointer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetAssociation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_native_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_index: Option<usize>,
    pub basis: String,
    pub containment: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseEvent {
    pub kind: String,
    pub counts: StreamCounts,
    pub member_digests: Vec<MemberDigest>,
    pub gaps: Vec<CollectionGap>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCounts {
    pub containers: u64,
    pub objects: u64,
    pub conversations: u64,
    pub messages: u64,
    pub assets: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberDigest {
    pub container_id: String,
    pub member: String,
    pub bytes: u64,
    pub sha256: String,
    pub decomposed: bool,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionGap {
    pub container_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ByteSpan>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Framed writer for `tapes-intake/1` streams.
pub struct StreamWriter<W: Write> {
    writer: io::BufWriter<W>,
    pub counts: StreamCounts,
}

impl<W: Write> StreamWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer: io::BufWriter::with_capacity(256 * 1024, writer),
            counts: StreamCounts::default(),
        }
    }

    pub fn write_json_line<T: Serialize>(&mut self, value: &T) -> Result<()> {
        serde_json::to_writer(&mut self.writer, value)?;
        self.writer.write_all(b"\n")?;
        Ok(())
    }

    pub fn write_object_slice(&mut self, header: &ObjectHeader, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 != header.bytes {
            bail!(
                "object {} frame length mismatch: header declares {}, slice has {}",
                header.object_id,
                header.bytes,
                bytes.len()
            );
        }
        self.write_json_line(header)?;
        self.writer.write_all(bytes)?;
        self.writer.write_all(b"\n")?;
        self.counts.objects += 1;
        Ok(())
    }

    pub fn write_object_reader<R: Read>(
        &mut self,
        header: &ObjectHeader,
        reader: &mut R,
    ) -> Result<()> {
        self.write_json_line(header)?;
        let mut remaining = header.bytes;
        let mut buffer = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read = reader.read(&mut buffer[..want])?;
            if read == 0 {
                bail!(
                    "object {} ended early with {} bytes still unread",
                    header.object_id,
                    remaining
                );
            }
            self.writer.write_all(&buffer[..read])?;
            remaining -= read as u64;
        }
        self.writer.write_all(b"\n")?;
        self.counts.objects += 1;
        Ok(())
    }

    pub fn write_object_with<F>(&mut self, header: &ObjectHeader, write_body: F) -> Result<()>
    where
        F: FnOnce(&mut dyn Write) -> Result<()>,
    {
        self.write_json_line(header)?;
        let mut counting = CountingWriter {
            inner: &mut self.writer,
            written: 0,
        };
        write_body(&mut counting)?;
        if counting.written != header.bytes {
            bail!(
                "object {} frame length mismatch: header declares {}, wrote {}",
                header.object_id,
                header.bytes,
                counting.written
            );
        }
        self.writer.write_all(b"\n")?;
        self.counts.objects += 1;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }
}

struct CountingWriter<'a, W: Write> {
    inner: &'a mut W,
    written: u64,
}

impl<W: Write> Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
