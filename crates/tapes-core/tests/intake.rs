use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use agent_tapes_core::input::InputFormat;
use agent_tapes_core::intake::json_stream::hex_sha256;
use agent_tapes_core::intake::wire::{
    AssetLocation, CloseEvent, ContainerEvent, ConversationEvent, MessageEvent, ObjectHeader,
    OpenEvent, INTAKE_CONTRACT_V1, PROFILE_CHATGPT_EXPORTER_V1, PROFILE_COS_V1,
    PROFILE_OPENAI_MAPPING_V1, PROFILE_PERPLEXITY_V1,
};
use agent_tapes_core::intake::{self, IntakeOptions};
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn intake_fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/intake")
}

struct ParsedStream {
    open: OpenEvent,
    containers: Vec<ContainerEvent>,
    objects: Vec<(ObjectHeader, Vec<u8>)>,
    conversations: Vec<ConversationEvent>,
    messages: Vec<MessageEvent>,
    assets: Vec<agent_tapes_core::intake::wire::AssetEvent>,
    close: CloseEvent,
    raw_events: Vec<Value>,
}

fn parse_stream(bytes: &[u8]) -> ParsedStream {
    let mut cursor = 0usize;
    let mut open = None;
    let mut containers = Vec::new();
    let mut objects = Vec::new();
    let mut conversations = Vec::new();
    let mut messages = Vec::new();
    let mut assets = Vec::new();
    let mut close: Option<CloseEvent> = None;
    let mut raw_events = Vec::new();

    while cursor < bytes.len() {
        let nl = bytes[cursor..]
            .iter()
            .position(|&b| b == b'\n')
            .expect("JSON header line must end with newline");
        let line = &bytes[cursor..cursor + nl];
        cursor += nl + 1;
        let value: Value = serde_json::from_slice(line).expect("valid JSON event line");
        let kind = value["kind"].as_str().expect("event has kind").to_owned();
        raw_events.push(value.clone());

        match kind.as_str() {
            "open" => {
                assert!(open.is_none(), "duplicate open event");
                open = Some(serde_json::from_value(value).unwrap());
            }
            "container" => {
                containers.push(serde_json::from_value(value).unwrap());
            }
            "object" => {
                let header: ObjectHeader = serde_json::from_value(value).unwrap();
                let len = header.bytes as usize;
                assert!(
                    cursor + len < bytes.len(),
                    "truncated raw frame for {}",
                    header.object_id
                );
                let frame = bytes[cursor..cursor + len].to_vec();
                cursor += len;
                assert_eq!(
                    bytes[cursor], b'\n',
                    "object frame {} must be followed by newline",
                    header.object_id
                );
                cursor += 1;
                let actual_sha = hex_sha256(&Sha256::digest(&frame));
                assert_eq!(
                    actual_sha, header.sha256,
                    "object {} raw frame digest mismatch",
                    header.object_id
                );
                objects.push((header, frame));
            }
            "conversation" => {
                conversations.push(serde_json::from_value(value).unwrap());
            }
            "message" => {
                messages.push(serde_json::from_value(value).unwrap());
            }
            "asset" => {
                assets.push(serde_json::from_value(value).unwrap());
            }
            "close" => {
                assert!(close.is_none(), "duplicate close event");
                close = Some(serde_json::from_value(value).unwrap());
            }
            other => panic!("unexpected event kind {other}"),
        }
    }

    let open = open.expect("stream must start with open");
    let close = close.expect("stream must end with close");
    assert_eq!(close.counts.containers as usize, containers.len());
    assert_eq!(close.counts.objects as usize, objects.len());
    assert_eq!(close.counts.conversations as usize, conversations.len());
    assert_eq!(close.counts.messages as usize, messages.len());
    assert_eq!(close.counts.assets as usize, assets.len());

    ParsedStream {
        open,
        containers,
        objects,
        conversations,
        messages,
        assets,
        close,
        raw_events,
    }
}

fn run_intake_to_bytes(path: &Path, format: InputFormat) -> Vec<u8> {
    let options = IntakeOptions::new(vec![path.to_path_buf()], format);
    let mut out = Vec::new();
    intake::run(&options, &mut out).unwrap();
    out
}

/// Canonicalize environment-dependent fields (`open.reader.build` and
/// `container.supplied_name`) and compute the SHA-256 of the entire framed
/// stream for golden-digest profile regression tests.
fn canonical_stream_digest(bytes: &[u8], canonical_name: &str) -> String {
    let mut cursor = 0usize;
    let mut hasher = Sha256::new();
    while cursor < bytes.len() {
        let nl = bytes[cursor..]
            .iter()
            .position(|&b| b == b'\n')
            .expect("line terminator");
        let line = &bytes[cursor..cursor + nl];
        cursor += nl + 1;
        let mut value: Value = serde_json::from_slice(line).unwrap();
        let kind = value["kind"].as_str().unwrap().to_owned();
        if kind == "open" {
            value["reader"] = json!({"package": "agent-tapes-core", "version": "canonical"});
        } else if kind == "container" {
            value["supplied_name"] = json!(canonical_name);
        }
        let canonical_line = serde_json::to_vec(&value).unwrap();
        hasher.update(&canonical_line);
        hasher.update(b"\n");
        if kind == "object" {
            let len = value["bytes"].as_u64().unwrap() as usize;
            hasher.update(&bytes[cursor..cursor + len]);
            hasher.update(b"\n");
            cursor += len + 1;
        }
    }
    hex_sha256(&hasher.finalize())
}

#[test]
fn openai_official_sharded_export_decomposes_shards_and_separates_reports_audio_and_chat_html() {
    let root = intake_fixtures_root().join("openai-official");
    let raw = run_intake_to_bytes(&root, InputFormat::Openai);
    let stream = parse_stream(&raw);

    assert_eq!(stream.open.contract, INTAKE_CONTRACT_V1);
    assert_eq!(stream.containers.len(), 1);
    let container = &stream.containers[0];

    // Mixed-conversation account HTML must be explicitly marked and unretained.
    let chat_html = container
        .members
        .iter()
        .find(|m| m.name == "chat.html")
        .expect("chat.html listed in member inventory");
    assert_eq!(chat_html.role, "mixed-account-html");
    assert!(chat_html.mixed_conversations);
    assert_eq!(chat_html.disposition_hint, "unretained-by-default");
    assert!(
        !stream
            .objects
            .iter()
            .any(|(h, _)| h.member.as_deref() == Some("chat.html")),
        "chat.html bytes must not be emitted by default"
    );

    // Exact shard SHA-256 reconstruction without storing shards twice.
    for shard_name in ["conversations-000.json", "conversations-001.json"] {
        let on_disk = fs::read(root.join(shard_name)).unwrap();
        let expected_sha = hex_sha256(&Sha256::digest(&on_disk));
        let digest_entry = stream
            .close
            .member_digests
            .iter()
            .find(|d| d.member == shard_name)
            .expect("shard digest in close");
        assert!(digest_entry.decomposed);
        assert!(digest_entry.complete);
        assert_eq!(digest_entry.sha256, expected_sha);
        assert_eq!(digest_entry.bytes, on_disk.len() as u64);

        let mut shard_objs: Vec<_> = stream
            .objects
            .iter()
            .filter(|(h, _)| h.member.as_deref() == Some(shard_name))
            .collect();
        shard_objs.sort_by_key(|(h, _)| h.span.unwrap().start);
        assert!(
            shard_objs.iter().any(|(h, _)| h.role == "shard-separator"),
            "shard must include separator spans"
        );
        let mut rebuilt = Vec::new();
        for (header, body) in shard_objs {
            let span = header.span.unwrap();
            assert_eq!(rebuilt.len() as u64, span.start);
            rebuilt.extend_from_slice(body);
            assert_eq!(rebuilt.len() as u64, span.end);
        }
        assert_eq!(
            rebuilt, on_disk,
            "shard {shard_name} must reconstruct byte-for-byte"
        );
    }

    // 3 conversations across 2 shards.
    assert_eq!(stream.conversations.len(), 3);
    for conv in &stream.conversations {
        assert_eq!(conv.service, "chatgpt");
        assert_eq!(conv.route, "openai-export");
        assert_eq!(conv.profile, PROFILE_OPENAI_MAPPING_V1);
        assert!(conv.gaps.is_empty());
    }

    // Off-branch node emitted alongside on-branch nodes.
    let off_branch = stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-a1-old")
        .expect("off-branch node must be emitted");
    assert!(!off_branch.on_branch);
    assert!(off_branch.branch_ordinal.is_none());
    assert_eq!(off_branch.parent_node_id.as_deref(), Some("node-u1"));

    // Verbatim text parts carry pointer + raw_span and NO duplicated inline text.
    let obj_by_id: HashMap<&str, &[u8]> = stream
        .objects
        .iter()
        .map(|(h, b)| (h.object_id.as_str(), b.as_slice()))
        .collect();
    let u1 = stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-u1")
        .unwrap();
    assert!(u1.on_branch);
    assert_eq!(u1.identity.service, "chatgpt");
    assert_eq!(u1.identity.conversation, "conv-chatgpt-001");
    assert_eq!(u1.identity.node, "node-u1");
    let p0 = &u1.parts[0];
    assert!(!p0.derived);
    assert!(
        p0.text.is_none(),
        "verbatim part must not duplicate text inline"
    );
    assert_eq!(p0.pointer, "/mapping/node-u1/message/content/parts/0");
    assert_eq!(p0.part_identity.part, 0);
    let span = p0.raw_span.unwrap();
    let raw_slice = &obj_by_id[p0.object_id.as_str()][span.start as usize..span.end as usize];
    let decoded: String = serde_json::from_slice(raw_slice).unwrap();
    assert_eq!(decoded, "Explain raw-target citations and voice defaults.");
    assert_eq!(
        p0.text_sha256.as_deref(),
        Some(hex_sha256(&Sha256::digest(decoded.as_bytes())).as_str())
    );

    // Deep research report is emitted as a distinct linked artifact, NEVER appended to a turn.
    let report_asset = stream
        .assets
        .iter()
        .find(|a| a.asset_kind == "deep-research-report")
        .expect("deep research report asset emitted");
    assert_eq!(
        report_asset.association.conversation_native_id.as_deref(),
        Some("conv-chatgpt-002")
    );
    assert_eq!(report_asset.association.basis, "source-manifest");
    assert!(report_asset.association.containment);
    assert_eq!(report_asset.association.node_id.as_deref(), Some("n2-a1"));
    let n2_a1 = stream
        .messages
        .iter()
        .find(|m| m.node_id == "n2-a1")
        .unwrap();
    assert_eq!(n2_a1.parts.len(), 1);
    assert!(n2_a1.parts[0].text.is_none());

    // WAV .dat audio detected from BOTH bytes and message part.
    let wav_member_asset = stream
        .assets
        .iter()
        .find(|a| {
            matches!(
                &a.location,
                AssetLocation::Object { member, .. } if member == "file_voice01.dat"
            )
        })
        .expect("file_voice01.dat asset emitted");
    assert_eq!(wav_member_asset.asset_kind, "audio");
    assert_eq!(wav_member_asset.media_type.as_deref(), Some("audio/wav"));
    let wav_part_asset = stream
        .assets
        .iter()
        .find(|a| {
            matches!(&a.location, AssetLocation::ReferenceOnly { .. })
                && a.native_file_id.as_deref() == Some("file_voice01")
        })
        .expect("audio message part asset emitted");
    assert_eq!(wav_part_asset.asset_kind, "audio");
    assert_eq!(wav_part_asset.media_type.as_deref(), Some("audio/wav"));

    // PNG and plain-text .dat assets detected accurately.
    let png_asset = stream
        .assets
        .iter()
        .find(|a| {
            matches!(
                &a.location,
                AssetLocation::Object { member, .. } if member == "file_img01.dat"
            )
        })
        .unwrap();
    assert_eq!(png_asset.asset_kind, "image");
    assert_eq!(png_asset.media_type.as_deref(), Some("image/png"));

    let note_asset = stream
        .assets
        .iter()
        .find(|a| {
            matches!(
                &a.location,
                AssetLocation::Object { member, .. } if member == "file_note01.dat"
            )
        })
        .unwrap();
    assert_eq!(note_asset.asset_kind, "text");
    assert_eq!(note_asset.media_type.as_deref(), Some("text/plain"));

    // Verify no semantic IR fields leaked into tapes-intake/1.
    for ev in &stream.raw_events {
        let obj = ev.as_object().unwrap();
        for forbidden in [
            "entities",
            "assertions",
            "concepts",
            "relations",
            "readings",
            "embeddings",
        ] {
            assert!(
                !obj.contains_key(forbidden),
                "tapes-intake/1 must remain free of semantic field {forbidden}"
            );
        }
    }
}

#[cfg(feature = "zip")]
#[test]
fn openai_official_zip_matches_directory_projection_and_hashes_once() {
    let dir = intake_fixtures_root().join("openai-official");
    let temp = TempDir::new().unwrap();
    let zip_path = temp.path().join("openai-official.zip");
    {
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        for name in entries {
            writer.start_file(&name, opts).unwrap();
            writer
                .write_all(&fs::read(dir.join(&name)).unwrap())
                .unwrap();
        }
        writer.finish().unwrap();
    }
    let expected_zip_sha = hex_sha256(&Sha256::digest(fs::read(&zip_path).unwrap()));

    let zip_stream = parse_stream(&run_intake_to_bytes(&zip_path, InputFormat::Openai));
    let dir_stream = parse_stream(&run_intake_to_bytes(&dir, InputFormat::Openai));

    assert_eq!(zip_stream.containers[0].container_kind, "zip");
    assert_eq!(
        zip_stream.containers[0].sha256.as_deref(),
        Some(expected_zip_sha.as_str())
    );
    assert_eq!(zip_stream.conversations, dir_stream.conversations);
    assert_eq!(zip_stream.messages, dir_stream.messages);
    assert_eq!(zip_stream.assets, dir_stream.assets);
    assert_eq!(
        zip_stream.close.member_digests,
        dir_stream.close.member_digests
    );
}

#[test]
fn chatgpt_exporter_lifts_inline_png_and_webp_and_matches_official_digests() {
    let openai_dir = intake_fixtures_root().join("openai-official");
    let exporter_file = intake_fixtures_root().join("chatgpt-exporter/conversations.json");

    let openai_stream = parse_stream(&run_intake_to_bytes(&openai_dir, InputFormat::Openai));
    let exporter_stream = parse_stream(&run_intake_to_bytes(
        &exporter_file,
        InputFormat::ChatgptExporter,
    ));

    assert_eq!(exporter_stream.conversations.len(), 2);
    assert_eq!(exporter_stream.conversations[0].service, "chatgpt");
    assert_eq!(exporter_stream.conversations[0].route, "chatgpt-exporter");
    assert_eq!(
        exporter_stream.conversations[0].profile,
        PROFILE_CHATGPT_EXPORTER_V1
    );

    // Identical node-u1 across official OpenAI and ChatGPT Exporter produces identical identity & content_sha256.
    let openai_u1 = openai_stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-u1")
        .unwrap();
    let exporter_u1 = exporter_stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-u1")
        .unwrap();
    assert_eq!(openai_u1.identity, exporter_u1.identity);
    assert_eq!(openai_u1.content_sha256, exporter_u1.content_sha256);

    // Inline PNG (in asset_pointer AND in assistant text) and inline WebP are lifted as exact span recipes.
    let obj_by_id: HashMap<&str, &[u8]> = exporter_stream
        .objects
        .iter()
        .map(|(h, b)| (h.object_id.as_str(), b.as_slice()))
        .collect();
    let expected_png_bytes = fs::read(openai_dir.join("file_img01.dat")).unwrap();
    let expected_png_sha = hex_sha256(&Sha256::digest(&expected_png_bytes));

    let inline_assets: Vec<_> = exporter_stream
        .assets
        .iter()
        .filter(|a| matches!(a.location, AssetLocation::InlineDataUri { .. }))
        .collect();
    assert_eq!(
        inline_assets.len(),
        3,
        "expected 2 PNG + 1 WebP inline assets"
    );

    let mut png_matches = 0;
    let mut webp_matches = 0;
    for asset in inline_assets {
        let AssetLocation::InlineDataUri {
            object_id,
            payload_span,
            encoding,
            ..
        } = &asset.location
        else {
            unreachable!();
        };
        assert_eq!(encoding, "base64");
        let b64_slice =
            &obj_by_id[object_id.as_str()][payload_span.start as usize..payload_span.end as usize];
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64_slice)
            .expect("valid base64 slice at payload_span");
        assert_eq!(
            asset.decoded_sha256.as_deref(),
            Some(hex_sha256(&Sha256::digest(&decoded)).as_str())
        );
        assert_eq!(asset.decoded_bytes, Some(decoded.len() as u64));
        if asset.media_type.as_deref() == Some("image/png") {
            assert_eq!(decoded, expected_png_bytes);
            assert_eq!(
                asset.decoded_sha256.as_deref(),
                Some(expected_png_sha.as_str())
            );
            png_matches += 1;
        } else if asset.media_type.as_deref() == Some("image/webp") {
            assert!(decoded.starts_with(b"RIFF") && &decoded[8..12] == b"WEBP");
            webp_matches += 1;
        }
    }
    assert_eq!(png_matches, 2);
    assert_eq!(webp_matches, 1);

    // Assistant text part carrying embedded base64 PNG emits sanitized derived text (no base64 blob) + asset-ref part.
    let exporter_a1 = exporter_stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-a1")
        .unwrap();
    assert!(exporter_a1.parts[0].derived);
    let sanitized = exporter_a1.parts[0].text.as_deref().unwrap();
    assert!(sanitized.contains("asset:asset-"));
    assert!(!sanitized.contains("data:image/png;base64,"));
}

#[test]
fn perplexity_export_decomposes_wrapper_and_preserves_verbatim_spans() {
    let path = intake_fixtures_root().join("perplexity/export.json");
    let raw = run_intake_to_bytes(&path, InputFormat::Perplexity);
    let stream = parse_stream(&raw);

    assert_eq!(stream.conversations.len(), 1);
    let conv = &stream.conversations[0];
    assert_eq!(conv.service, "perplexity");
    assert_eq!(conv.route, "perplexity");
    assert_eq!(conv.profile, PROFILE_PERPLEXITY_V1);
    assert_eq!(conv.native_id, "pplx-001");
    assert_eq!(stream.messages.len(), 4);

    // Wrapper file reconstructs byte-for-byte from emitted separator + record objects.
    let on_disk = fs::read(&path).unwrap();
    let mut objs = stream.objects.clone();
    objs.sort_by_key(|(h, _)| h.span.unwrap().start);
    let rebuilt: Vec<u8> = objs.into_iter().flat_map(|(_, b)| b).collect();
    assert_eq!(rebuilt, on_disk);
}

#[test]
fn cos_multi_object_directory_emits_chatgpt_service_cos_route_and_tool_messages() {
    let openai_dir = intake_fixtures_root().join("openai-official");
    let cos_dir = intake_fixtures_root().join("cos/sessions");

    let openai_stream = parse_stream(&run_intake_to_bytes(&openai_dir, InputFormat::Openai));
    let cos_stream = parse_stream(&run_intake_to_bytes(&cos_dir, InputFormat::Cos));

    assert_eq!(cos_stream.conversations.len(), 1);
    let conv = &cos_stream.conversations[0];
    assert_eq!(conv.service, "chatgpt");
    assert_eq!(conv.route, "cos");
    assert_eq!(conv.profile, PROFILE_COS_V1);
    assert_eq!(conv.native_id, "conv-chatgpt-001");
    assert_eq!(conv.object_ids.len(), 5, "meta.json + 4 message files");
    assert!(conv.coverage.observation_only);

    // COS tool_call is emitted as a message of kind `tool`.
    let tool_msg = cos_stream
        .messages
        .iter()
        .find(|m| m.node_id == "cos-call-1")
        .expect("COS tool_call emitted as tool message");
    assert_eq!(tool_msg.role, "tool");
    assert_eq!(tool_msg.message_kind, "tool");
    assert_eq!(
        tool_msg.tool.as_ref().and_then(|t| t.name.as_deref()),
        Some("web.run")
    );

    // Shared node-u1 across OpenAI official and COS has identical identity and content_sha256.
    let openai_u1 = openai_stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-u1")
        .unwrap();
    let cos_u1 = cos_stream
        .messages
        .iter()
        .find(|m| m.node_id == "node-u1")
        .unwrap();
    assert_eq!(openai_u1.identity, cos_u1.identity);
    assert_eq!(openai_u1.content_sha256, cos_u1.content_sha256);
}

#[test]
fn scoped_gaps_never_contaminate_sibling_conversations() {
    let temp = TempDir::new().unwrap();
    let shard = temp.path().join("shard.json");
    let big_conv = json!({
        "conversation_id": "conv-oversized",
        "title": "Big",
        "current_node": "n1",
        "mapping": {
            "n1": {
                "parent": null,
                "message": {
                    "id": "n1",
                    "author": {"role": "user"},
                    "content": {"content_type": "text", "parts": ["x".repeat(4096)]}
                }
            }
        }
    });
    let small_conv = json!({
        "conversation_id": "conv-sibling",
        "title": "Sibling",
        "current_node": "s1",
        "mapping": {
            "s1": {
                "parent": null,
                "message": {
                    "id": "s1",
                    "author": {"role": "user"},
                    "content": {"content_type": "text", "parts": ["clean sibling"]}
                }
            }
        }
    });
    fs::write(
        &shard,
        serde_json::to_vec(&json!([big_conv, small_conv])).unwrap(),
    )
    .unwrap();

    let mut opts = IntakeOptions::new(vec![shard], InputFormat::Openai);
    opts.max_record_bytes = Some(1024);
    let mut out = Vec::new();
    intake::run(&opts, &mut out).unwrap();
    let stream = parse_stream(&out);

    assert_eq!(stream.conversations.len(), 1);
    assert_eq!(stream.conversations[0].native_id, "conv-sibling");
    assert!(
        stream.conversations[0].gaps.is_empty(),
        "skipped record must never contaminate sibling conversation gaps"
    );
    assert_eq!(stream.close.gaps.len(), 1);
    assert_eq!(stream.close.gaps[0].reason, "record-bytes-bound");
}

#[test]
fn emits_all_nodes_parts_and_long_bodies_without_legacy_caps() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("many.json");

    let mut mapping = serde_json::Map::new();
    let mut prev: Option<String> = None;
    for i in 0..4_200usize {
        let id = format!("n-{i:05}");
        let parts: Vec<Value> = if i == 0 {
            (0..150).map(|p| json!(format!("part-{p}"))).collect()
        } else if i == 1 {
            vec![json!("y".repeat(70_000))]
        } else {
            vec![json!("ok")]
        };
        mapping.insert(
            id.clone(),
            json!({
                "id": id,
                "parent": prev,
                "message": {
                    "id": id,
                    "author": {"role": if i % 2 == 0 { "user" } else { "assistant" }},
                    "content": {"content_type": "text", "parts": parts}
                }
            }),
        );
        prev = Some(id);
    }
    let conv = json!([{
        "conversation_id": "conv-uncapped",
        "title": "Uncapped",
        "current_node": prev,
        "mapping": mapping
    }]);
    fs::write(&file, serde_json::to_vec(&conv).unwrap()).unwrap();

    let stream = parse_stream(&run_intake_to_bytes(&file, InputFormat::Openai));
    assert_eq!(stream.messages.len(), 4_200);
    assert_eq!(stream.messages[0].parts.len(), 150);
    assert_eq!(stream.messages[1].parts[0].text_chars, Some(70_000));
}

#[test]
fn profile_golden_digests_guard_against_silent_drift() {
    let root = intake_fixtures_root();
    let golden_path = root.join("golden-digests.json");

    let cases = [
        (
            PROFILE_OPENAI_MAPPING_V1,
            "openai-official",
            InputFormat::Openai,
        ),
        (
            PROFILE_CHATGPT_EXPORTER_V1,
            "chatgpt-exporter/conversations.json",
            InputFormat::ChatgptExporter,
        ),
        (
            PROFILE_PERPLEXITY_V1,
            "perplexity/export.json",
            InputFormat::Perplexity,
        ),
        (PROFILE_COS_V1, "cos/sessions", InputFormat::Cos),
    ];

    let mut actual = BTreeMap::new();
    for (profile, rel, format) in cases {
        let raw = run_intake_to_bytes(&root.join(rel), format);
        let digest = canonical_stream_digest(&raw, rel);
        actual.insert(profile.to_owned(), digest);
    }

    if std::env::var("TAPES_UPDATE_INTAKE_GOLDENS").ok().as_deref() == Some("1") {
        let doc = json!({
            "contract": INTAKE_CONTRACT_V1,
            "profiles": actual,
        });
        fs::write(
            &golden_path,
            format!("{}\n", serde_json::to_string_pretty(&doc).unwrap()),
        )
        .unwrap();
        return;
    }

    let expected_doc: Value = serde_json::from_slice(
        &fs::read(&golden_path).expect("golden-digests.json must exist in fixtures/intake"),
    )
    .unwrap();
    assert_eq!(expected_doc["contract"], INTAKE_CONTRACT_V1);
    let expected = expected_doc["profiles"].as_object().unwrap();
    for (profile, actual_digest) in &actual {
        let expected_digest = expected
            .get(profile)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("missing golden digest for profile {profile}"));
        assert_eq!(
            actual_digest, expected_digest,
            "projection output for {profile} drifted without a profile version bump"
        );
    }
}

/// Streaming sink that verifies `tapes-intake/1` frame headers and hashes raw
/// object frames on the fly without retaining multi-megabyte frames in memory.
struct StreamingVerifierSink {
    mode: SinkMode,
    line_buf: Vec<u8>,
    frame_remaining: u64,
    frame_hasher: Sha256,
    frame_expected_sha: String,
    objects_seen: u64,
    conversations_seen: u64,
    lifted_assets: Vec<Value>,
    saw_close: bool,
}

enum SinkMode {
    HeaderLine,
    ObjectFrame,
    FrameNewline,
}

impl StreamingVerifierSink {
    fn new() -> Self {
        Self {
            mode: SinkMode::HeaderLine,
            line_buf: Vec::new(),
            frame_remaining: 0,
            frame_hasher: Sha256::new(),
            frame_expected_sha: String::new(),
            objects_seen: 0,
            conversations_seen: 0,
            lifted_assets: Vec::new(),
            saw_close: false,
        }
    }
}

impl Write for StreamingVerifierSink {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let total = buf.len();
        while !buf.is_empty() {
            match self.mode {
                SinkMode::HeaderLine => {
                    if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        self.line_buf.extend_from_slice(&buf[..pos]);
                        buf = &buf[pos + 1..];
                        let val: Value = serde_json::from_slice(&self.line_buf)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        self.line_buf.clear();
                        match val["kind"].as_str().unwrap_or("") {
                            "object" => {
                                self.frame_remaining = val["bytes"].as_u64().unwrap();
                                self.frame_expected_sha =
                                    val["sha256"].as_str().unwrap().to_owned();
                                self.frame_hasher = Sha256::new();
                                self.objects_seen += 1;
                                self.mode = if self.frame_remaining == 0 {
                                    SinkMode::FrameNewline
                                } else {
                                    SinkMode::ObjectFrame
                                };
                            }
                            "conversation" => self.conversations_seen += 1,
                            "asset" => self.lifted_assets.push(val),
                            "close" => self.saw_close = true,
                            _ => {}
                        }
                    } else {
                        self.line_buf.extend_from_slice(buf);
                        break;
                    }
                }
                SinkMode::ObjectFrame => {
                    let take = (buf.len() as u64).min(self.frame_remaining) as usize;
                    self.frame_hasher.update(&buf[..take]);
                    self.frame_remaining -= take as u64;
                    buf = &buf[take..];
                    if self.frame_remaining == 0 {
                        let actual = hex_sha256(&self.frame_hasher.finalize_reset());
                        assert_eq!(actual, self.frame_expected_sha);
                        self.mode = SinkMode::FrameNewline;
                    }
                }
                SinkMode::FrameNewline => {
                    assert_eq!(buf[0], b'\n');
                    buf = &buf[1..];
                    self.mode = SinkMode::HeaderLine;
                }
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn streams_over_70mb_inline_base64_conversation_without_64mib_cap() {
    let temp = TempDir::new().unwrap();
    let big_file = temp.path().join("over-70mb-exporter.json");

    // Construct a synthetic ~54 MiB binary payload (~72 MiB base64) so the
    // single conversation JSON exceeds 70 MB (well above the removed 64 MiB cap).
    let raw_payload_len: usize = 54 * 1024 * 1024;
    let chunk_raw = vec![0x5Au8; 3 * 1024]; // 3 KiB -> exact 4 KiB base64, no padding mid-stream
    let chunk_b64 = base64::engine::general_purpose::STANDARD.encode(&chunk_raw);
    let repeats = raw_payload_len / chunk_raw.len();

    let mut expected_payload_hasher = Sha256::new();
    {
        let mut f = io::BufWriter::with_capacity(256 * 1024, fs::File::create(&big_file).unwrap());
        f.write_all(
            br#"{"id":"conv-huge-70mb","title":"Huge Inline Image","current_node":"n1","mapping":{"n1":{"id":"n1","parent":null,"message":{"id":"n1","author":{"role":"assistant"},"content":{"content_type":"multimodal_text","parts":["Summary text.",{"content_type":"image_asset_pointer","asset_pointer":"data:image/png;base64,"#,
        )
        .unwrap();
        for _ in 0..repeats {
            expected_payload_hasher.update(&chunk_raw);
            f.write_all(chunk_b64.as_bytes()).unwrap();
        }
        f.write_all(br#"","width":2048,"height":2048}]}}}}}"#)
            .unwrap();
        f.flush().unwrap();
    }
    let file_size = fs::metadata(&big_file).unwrap().len();
    assert!(
        file_size > 70 * 1024 * 1024,
        "synthetic conversation must exceed 70 MB, got {file_size}"
    );
    let expected_sha = hex_sha256(&expected_payload_hasher.finalize());

    let opts = IntakeOptions::new(vec![big_file], InputFormat::ChatgptExporter);
    let mut sink = StreamingVerifierSink::new();
    intake::run(&opts, &mut sink).unwrap();

    assert!(sink.saw_close);
    assert_eq!(sink.conversations_seen, 1);
    assert_eq!(sink.objects_seen, 1);
    assert_eq!(sink.lifted_assets.len(), 1);
    assert_eq!(
        sink.lifted_assets[0]["decoded_bytes"].as_u64(),
        Some((repeats * chunk_raw.len()) as u64)
    );
    assert_eq!(
        sink.lifted_assets[0]["decoded_sha256"].as_str(),
        Some(expected_sha.as_str())
    );

    // Check Linux resident memory stayed bounded well below 256 MiB.
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        if let Some(line) = status.lines().find(|l| l.starts_with("VmRSS:")) {
            let kb: u64 = line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            assert!(
                kb < 256 * 1024,
                "resident memory {kb} KiB exceeded 256 MiB bound while streaming >70 MB record"
            );
        }
    }
}

#[test]
fn openai_official_root_index_html_is_classified_as_mixed_account_html() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("openai-export");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("export_manifest.json"),
        br#"{"version":1,"logical_files":{"conversations.json":{"files":["conversations-000.json"],"sharded":false}},"export_files":[{"path":"conversations-000.json"},{"path":"index.html"}]}"#,
    )
    .unwrap();
    fs::write(
        root.join("conversations-000.json"),
        br#"[{"id":"conv-idx","title":"Test","current_node":"n1","mapping":{"n1":{"id":"n1","parent":null,"message":{"id":"n1","author":{"role":"user"},"content":{"content_type":"text","parts":["hi"]}}}}}]"#,
    )
    .unwrap();
    fs::write(
        root.join("index.html"),
        b"<!doctype html><html><head><title>Export</title></head><body></body></html>",
    )
    .unwrap();

    let opts = IntakeOptions::new(vec![root], InputFormat::Openai);
    let mut out = Vec::new();
    intake::run(&opts, &mut out).unwrap();

    let mut idx = 0usize;
    let mut found_index = None;
    while idx < out.len() {
        let nl = out[idx..].iter().position(|&b| b == b'\n').unwrap() + idx;
        let ev: Value = serde_json::from_slice(&out[idx..nl]).unwrap();
        idx = nl + 1;
        if ev["kind"] == "object" {
            let n = ev["bytes"].as_u64().unwrap() as usize;
            idx += n + 1;
        } else if ev["kind"] == "container" {
            for m in ev["members"].as_array().unwrap() {
                if m["name"] == "index.html" {
                    found_index = Some(m.clone());
                }
            }
        }
    }
    let m = found_index.expect("index.html member must appear in container inventory");
    assert_eq!(m["role"], "mixed-account-html");
    assert_eq!(m["disposition_hint"], "unretained-by-default");
    assert_eq!(m["mixed_conversations"], true);
}

#[cfg(feature = "zip")]
fn write_synthetic_zip(path: &Path, members: &[(&str, &[u8])]) {
    let file = fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, bytes) in members {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
}

#[cfg(feature = "zip")]
#[test]
fn auto_format_distinguishes_chatgpt_exporter_zips_from_official_openai_zips() {
    let temp = TempDir::new().unwrap();
    let mapping_with_conversation_id = br#"[{"conversation_id":"conv-auto-1","id":"conv-auto-1","title":"Synthetic Auto Detection","create_time":1765000000.0,"update_time":1765000060.0,"current_node":"n1","mapping":{"root":{"id":"root","parent":null,"children":["n1"],"message":null},"n1":{"id":"n1","parent":"root","children":[],"message":{"id":"n1","author":{"role":"user"},"create_time":1765000010.0,"content":{"content_type":"text","parts":["hello"]}}}}}]"#;

    // 1. Official OpenAI ZIP (sharded + export_manifest.json) -> openai-export / openai-mapping/1.
    let official_dir = intake_fixtures_root().join("openai-official");
    let official_sharded_zip = temp.path().join("openai-sharded.zip");
    {
        let mut entries: Vec<_> = fs::read_dir(&official_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        entries.sort();
        let files: Vec<(String, Vec<u8>)> = entries
            .into_iter()
            .map(|name| {
                let bytes = fs::read(official_dir.join(&name)).unwrap();
                (name, bytes)
            })
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(n, b)| (n.as_str(), b.as_slice()))
            .collect();
        write_synthetic_zip(&official_sharded_zip, &refs);
    }
    let sharded_stream = parse_stream(&run_intake_to_bytes(
        &official_sharded_zip,
        InputFormat::Auto,
    ));
    assert!(!sharded_stream.conversations.is_empty());
    for conv in &sharded_stream.conversations {
        assert_eq!(conv.route, "openai-export");
        assert_eq!(conv.profile, PROFILE_OPENAI_MAPPING_V1);
    }

    // 2. Classic official OpenAI ZIP (conversations.json + user.json + chat.html) -> openai-export / openai-mapping/1.
    let official_classic_zip = temp.path().join("openai-classic.zip");
    write_synthetic_zip(
        &official_classic_zip,
        &[
            ("conversations.json", mapping_with_conversation_id),
            ("user.json", br#"{"id":"user-1"}"#),
            (
                "chat.html",
                b"<!doctype html><html><body><script>var jsonData = [];</script></body></html>",
            ),
        ],
    );
    let classic_stream = parse_stream(&run_intake_to_bytes(
        &official_classic_zip,
        InputFormat::Auto,
    ));
    assert_eq!(classic_stream.conversations.len(), 1);
    assert_eq!(classic_stream.conversations[0].route, "openai-export");
    assert_eq!(
        classic_stream.conversations[0].profile,
        PROFILE_OPENAI_MAPPING_V1
    );

    // 3. Official OpenAI sharded ZIP without manifest (conversations-000.json + index.html) -> openai-export / openai-mapping/1.
    let official_no_manifest_zip = temp.path().join("openai-sharded-no-manifest.zip");
    write_synthetic_zip(
        &official_no_manifest_zip,
        &[
            ("conversations-000.json", mapping_with_conversation_id),
            (
                "index.html",
                b"<!doctype html><html><head><title>Export</title></head><body></body></html>",
            ),
        ],
    );
    let no_manifest_stream = parse_stream(&run_intake_to_bytes(
        &official_no_manifest_zip,
        InputFormat::Auto,
    ));
    assert_eq!(no_manifest_stream.conversations.len(), 1);
    assert_eq!(no_manifest_stream.conversations[0].route, "openai-export");
    assert_eq!(
        no_manifest_stream.conversations[0].profile,
        PROFILE_OPENAI_MAPPING_V1
    );

    // 4. ChatGPT Exporter ZIP containing chatgpt-export-2026-12.json -> chatgpt-exporter / chatgpt-exporter/1.
    let exporter_named_zip = temp.path().join("chatgpt-exporter-named.zip");
    write_synthetic_zip(
        &exporter_named_zip,
        &[("chatgpt-export-2026-12.json", mapping_with_conversation_id)],
    );
    let exporter_named_stream =
        parse_stream(&run_intake_to_bytes(&exporter_named_zip, InputFormat::Auto));
    assert_eq!(exporter_named_stream.conversations.len(), 1);
    assert_eq!(
        exporter_named_stream.conversations[0].route,
        "chatgpt-exporter"
    );
    assert_eq!(
        exporter_named_stream.conversations[0].profile,
        PROFILE_CHATGPT_EXPORTER_V1
    );

    // 5. ChatGPT Exporter ZIP with a single non-official conversation array JSON -> chatgpt-exporter / chatgpt-exporter/1.
    let exporter_generic_zip = temp.path().join("chatgpt-exporter-generic.zip");
    write_synthetic_zip(
        &exporter_generic_zip,
        &[("archive-snapshot.json", mapping_with_conversation_id)],
    );
    let exporter_generic_stream = parse_stream(&run_intake_to_bytes(
        &exporter_generic_zip,
        InputFormat::Auto,
    ));
    assert_eq!(exporter_generic_stream.conversations.len(), 1);
    assert_eq!(
        exporter_generic_stream.conversations[0].route,
        "chatgpt-exporter"
    );
    assert_eq!(
        exporter_generic_stream.conversations[0].profile,
        PROFILE_CHATGPT_EXPORTER_V1
    );

    // 6. Bare conversations.json ZIP without companion files:
    //    - plain official mapping record -> openai-export / openai-mapping/1
    //    - mapping record with inlined data:image/ asset_pointer -> chatgpt-exporter / chatgpt-exporter/1
    let bare_openai_zip = temp.path().join("bare-openai-conversations.zip");
    write_synthetic_zip(
        &bare_openai_zip,
        &[("conversations.json", mapping_with_conversation_id)],
    );
    let bare_openai_stream =
        parse_stream(&run_intake_to_bytes(&bare_openai_zip, InputFormat::Auto));
    assert_eq!(bare_openai_stream.conversations.len(), 1);
    assert_eq!(bare_openai_stream.conversations[0].route, "openai-export");
    assert_eq!(
        bare_openai_stream.conversations[0].profile,
        PROFILE_OPENAI_MAPPING_V1
    );

    let inline_image_mapping = br#"[{"conversation_id":"conv-inline-1","id":"conv-inline-1","title":"Inline Image","current_node":"n1","mapping":{"root":{"id":"root","parent":null,"children":["n1"],"message":null},"n1":{"id":"n1","parent":"root","children":[],"message":{"id":"n1","author":{"role":"assistant"},"content":{"content_type":"multimodal_text","parts":[{"content_type":"image_asset_pointer","asset_pointer":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGPQqv8PAAJ/AamOeEKWAAAAAElFTkSuQmCC","width":1,"height":1}]}}}}}]"#;
    let bare_exporter_zip = temp.path().join("bare-exporter-conversations.zip");
    write_synthetic_zip(
        &bare_exporter_zip,
        &[("conversations.json", inline_image_mapping)],
    );
    let bare_exporter_stream =
        parse_stream(&run_intake_to_bytes(&bare_exporter_zip, InputFormat::Auto));
    assert_eq!(bare_exporter_stream.conversations.len(), 1);
    assert_eq!(
        bare_exporter_stream.conversations[0].route,
        "chatgpt-exporter"
    );
    assert_eq!(
        bare_exporter_stream.conversations[0].profile,
        PROFILE_CHATGPT_EXPORTER_V1
    );

    // 7. Perplexity ZIP with a single non-conversations.json member still detects as perplexity / perplexity/1.
    let perplexity_bytes = fs::read(intake_fixtures_root().join("perplexity/export.json")).unwrap();
    let perplexity_zip = temp.path().join("perplexity-export.zip");
    write_synthetic_zip(&perplexity_zip, &[("export.json", &perplexity_bytes)]);
    let perplexity_stream = parse_stream(&run_intake_to_bytes(&perplexity_zip, InputFormat::Auto));
    assert!(!perplexity_stream.conversations.is_empty());
    for conv in &perplexity_stream.conversations {
        assert_eq!(conv.route, "perplexity");
        assert_eq!(conv.profile, PROFILE_PERPLEXITY_V1);
    }
}
