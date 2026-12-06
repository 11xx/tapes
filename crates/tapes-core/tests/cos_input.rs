use std::fs;
use std::path::{Path, PathBuf};

use agent_tapes_core::backend::{Backend, Query};
use agent_tapes_core::content::ContentPart;
use agent_tapes_core::evidence;
use agent_tapes_core::input::{InputBackend, InputFormat, InputOptions};
use agent_tapes_core::model::{EmptyTextTailReason, TurnKind, TurnSelection};
use base64::Engine as _;
use serde_json::Value;
use tempfile::TempDir;

const ID: &str = "11111111-2222-4333-8444-555555555555";
const ID_B: &str = "22222222-3333-4444-8555-666666666666";

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cos/sessions")
}

fn backend(root: &Path) -> InputBackend {
    InputBackend::new(InputOptions::new(vec![root.into()], InputFormat::Cos)).unwrap()
}

fn copy_fixture_session(dest: &Path, id: &str) {
    let source = fixture_root().join("2026-12-05-aabb1234");
    fs::create_dir_all(dest.join("messages")).unwrap();
    let mut meta: Value =
        serde_json::from_slice(&fs::read(source.join("meta.json")).unwrap()).unwrap();
    meta["conversationId"] = Value::String(id.to_owned());
    meta["chatIds"] = serde_json::json!([id]);
    fs::write(dest.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    for file in [
        "messages/aaa111.json",
        "messages/bbb222.json",
        "messages/ccc333.json",
        "messages/ddd444.json",
    ] {
        fs::copy(source.join(file), dest.join(file)).unwrap();
    }
}

#[test]
fn cos_reads_observed_messages_and_preserves_partial_coverage() {
    let backend = backend(&fixture_root());
    let list = backend.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    let session = &list.sessions[0];
    assert_eq!(session.id, ID);
    assert_eq!(session.source.origin, "cos");
    assert_eq!(session.title.as_deref(), Some("Synthetic COS thread"));
    assert_eq!(
        session.started_at.unwrap().timestamp_millis(),
        1796457600000
    );
    let transcript = backend.transcript(session, 10).unwrap();
    assert_eq!(transcript.turns.len(), 3);
    assert_eq!(transcript.turns[0].kind, TurnKind::Operator);
    assert_eq!(transcript.turns[0].text, "hello from user");
    assert_eq!(transcript.turns[1].kind, TurnKind::Assistant);
    assert_eq!(transcript.turns[1].text, "hello from assistant");
    assert_eq!(transcript.turns[1].native_id.as_deref(), Some("msg-a1"));
    assert_eq!(
        transcript.turns[1].ts.unwrap().timestamp_millis(),
        1796457590000
    );
    assert_eq!(transcript.turns[2].kind, TurnKind::Tool);
    assert!(transcript.turns[2]
        .text
        .contains("file_00000000000000000000000000000001"));
    assert!(transcript.turns[2].text.contains("1024x1024"));
    assert_eq!(transcript.artifacts.len(), 1);
    assert_eq!(transcript.artifacts[0].kind, "cos-native-image");
    assert_eq!(
        transcript.artifacts[0].identity.as_deref(),
        Some("file_00000000000000000000000000000001")
    );
    let exchange = transcript.clone().project(TurnSelection::EXCHANGE, 10);
    assert_eq!(exchange.turns.len(), 2);
    let read = transcript.read.unwrap();
    assert_eq!(read.records.len(), 3);
    assert_eq!(read.record_sha256.len(), 3);
    assert!(read
        .gaps
        .iter()
        .any(|gap| gap.reason.contains("observation-only")));
    assert!(!read
        .gaps
        .iter()
        .any(|gap| gap.reason.contains("unrecognized-kind")));
    assert_eq!(
        transcript.turns[1]
            .record_ref
            .as_ref()
            .unwrap()
            .pointer
            .as_deref(),
        Some("/messages/bbb222.json")
    );
}

#[test]
fn cos_accepts_one_session_directory_and_reports_corrupt_message() {
    let root = TempDir::new().unwrap();
    let session = root.path().join("2026-12-05-aabb1234");
    let source = fixture_root().join("2026-12-05-aabb1234");
    fs::create_dir_all(session.join("messages")).unwrap();
    for file in ["meta.json", "messages/aaa111.json", "messages/bbb222.json"] {
        fs::copy(source.join(file), session.join(file)).unwrap();
    }
    fs::write(session.join("messages/corrupt.json"), b"{not JSON").unwrap();
    let backend = backend(&session);
    let list = backend.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    let transcript = backend.transcript(&list.sessions[0], 10).unwrap();
    assert_eq!(transcript.turns.len(), 2);
    assert!(transcript
        .read
        .unwrap()
        .gaps
        .iter()
        .any(|gap| gap.reason.contains("corrupt.json")));
}

#[test]
fn cos_duplicate_conversation_id_requires_occurrence() {
    let root = TempDir::new().unwrap();
    let source = fixture_root().join("2026-12-05-aabb1234");
    for name in ["2026-12-05-aabb1234", "2026-12-06-aabb1234"] {
        let session = root.path().join(name);
        fs::create_dir_all(session.join("messages")).unwrap();
        fs::copy(source.join("meta.json"), session.join("meta.json")).unwrap();
    }
    let backend = backend(root.path());
    let list = backend.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 2);
    assert!(backend.locate(ID).is_err());
    assert_ne!(list.sessions[0].occurrence, list.sessions[1].occurrence);
}

#[test]
fn cos_refuses_symlink_and_missing_identity() {
    let root = TempDir::new().unwrap();
    let session = root.path().join("2026-12-05-aabb1234");
    fs::create_dir_all(&session).unwrap();
    let malformed: Value = serde_json::json!({"id":"only-session-id","title":"no chat id"});
    fs::write(
        session.join("meta.json"),
        serde_json::to_vec(&malformed).unwrap(),
    )
    .unwrap();
    assert!(backend(root.path()).list(&Query::unscoped(10)).is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // A symlinked meta.json must be refused even when a valid sibling session exists.
        copy_fixture_session(&root.path().join("2026-12-06-valid111"), ID_B);
        fs::remove_file(session.join("meta.json")).unwrap();
        symlink(
            fixture_root().join("2026-12-05-aabb1234/meta.json"),
            session.join("meta.json"),
        )
        .unwrap();
        let error = backend(root.path()).list(&Query::unscoped(10)).unwrap_err();
        assert!(
            format!("{error:#}").contains("symlink"),
            "expected symlink refusal, got: {error:#}"
        );
    }
}

#[test]
fn cos_oversized_record_is_reported_not_read() {
    let root = TempDir::new().unwrap();
    let source = fixture_root().join("2026-12-05-aabb1234");
    let session = root.path().join("2026-12-05-aabb1234");
    fs::create_dir_all(session.join("messages")).unwrap();
    fs::copy(source.join("meta.json"), session.join("meta.json")).unwrap();
    fs::write(session.join("messages/large.json"), vec![b'x'; 4096]).unwrap();
    let mut options = InputOptions::new(vec![root.path().to_path_buf()], InputFormat::Cos);
    options.record_bytes = 1024;
    let backend = InputBackend::new(options).unwrap();
    let list = backend.list(&Query::unscoped(10)).unwrap();
    let transcript = backend.transcript(&list.sessions[0], 10).unwrap();
    assert!(transcript
        .read
        .unwrap()
        .gaps
        .iter()
        .any(|gap| gap.reason == "messages/large.json: record-bytes-bound"));
}

#[test]
fn cos_known_missing_identity_does_not_block_exact_lookup() {
    let root = TempDir::new().unwrap();
    let valid = root.path().join("2026-12-05-aabb1234");
    let unknown = root.path().join("2026-12-06-unknown1");
    fs::create_dir_all(valid.join("messages")).unwrap();
    fs::create_dir_all(&unknown).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        valid.join("meta.json"),
    )
    .unwrap();
    fs::write(unknown.join("meta.json"), b"{\"id\":\"local-only\"}").unwrap();
    let backend = backend(root.path());
    assert!(backend.locate(ID).unwrap().is_some());
    let list = backend.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.scanned, 2);
    assert!(!list.scan_truncated);
}

#[test]
fn cos_malformed_meta_or_populated_chat_ids_blocks_exact_lookup() {
    let root = TempDir::new().unwrap();
    copy_fixture_session(&root.path().join("2026-12-05-valid111"), ID);
    let non_object = root.path().join("2026-12-06-array111");
    fs::create_dir_all(&non_object).unwrap();
    fs::write(non_object.join("meta.json"), b"[]").unwrap();

    let b = backend(root.path());
    let list = b.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert!(list.scan_truncated);
    assert!(b.locate(ID).is_err());

    fs::write(
        non_object.join("meta.json"),
        serde_json::to_vec(&serde_json::json!({
            "id": "2026-12-06-array111",
            "conversationId": null,
            "chatIds": [ID_B]
        }))
        .unwrap(),
    )
    .unwrap();
    let b2 = backend(root.path());
    let list2 = b2.list(&Query::unscoped(10)).unwrap();
    assert!(list2.scan_truncated);
    assert!(b2.locate(ID).is_err());
}

#[test]
fn cos_empty_session_never_claims_empty_complete_projection() {
    let root = TempDir::new().unwrap();
    let session = root.path().join("2026-12-05-aabb1234");
    fs::create_dir_all(&session).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        session.join("meta.json"),
    )
    .unwrap();
    let b = backend(root.path());
    let listed = b.list(&Query::unscoped(10)).unwrap();
    let transcript = b.transcript(&listed.sessions[0], 10).unwrap();
    assert!(transcript.turns.is_empty());
    assert_eq!(
        transcript.text_tail.as_ref().unwrap().empty_reason,
        Some(EmptyTextTailReason::NoOperatorAssistantTextInRead)
    );
}

#[test]
fn cos_scan_budget_truncates_listing_instead_of_dropping_reached_sessions() {
    let root = TempDir::new().unwrap();
    copy_fixture_session(&root.path().join("2026-12-05-first001"), ID);
    copy_fixture_session(&root.path().join("2026-12-06-second02"), ID_B);
    let mut options = InputOptions::new(vec![root.path().to_path_buf()], InputFormat::Cos);
    // Enough to read the first session completely, not enough for the second.
    options.scan_bytes = 1_400;
    let b = InputBackend::new(options).unwrap();
    let list = b.list(&Query::unscoped(10)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].id, ID);
    assert!(list.scan_truncated);
    assert!(b.locate(ID).is_err());
    let occ = list.sessions[0].occurrence.as_deref().unwrap();
    assert!(b.locate_occurrence(occ).unwrap().is_some());
}

#[test]
fn cos_evidence_write_refuses_in_core() {
    let root = TempDir::new().unwrap();
    let b = backend(&fixture_root());
    let session = b.locate(ID).unwrap().unwrap();
    let transcript = b.transcript(&session, 10).unwrap();
    let json_path = root.path().join("bundle.json");
    let error = match evidence::write(&transcript, &json_path) {
        Ok(_) => panic!("expected COS evidence write to fail"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("unavailable for COS"),
        "expected COS evidence refusal, got: {error:#}"
    );
}

#[test]
fn cos_missing_seq_sorts_after_explicit_seq() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("2026-12-05-aabb1234");
    fs::create_dir_all(path.join("messages")).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        path.join("meta.json"),
    )
    .unwrap();
    fs::write(
        path.join("messages/a_noseq.json"),
        serde_json::to_vec(&serde_json::json!({
            "kind": "assistant_message",
            "messageId": "m-noseq",
            "message": {"text": "without seq"}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        path.join("messages/z_seq1.json"),
        serde_json::to_vec(&serde_json::json!({
            "kind": "user_message",
            "messageId": "m-seq1",
            "seq": 1,
            "message": {"text": "with seq 1"}
        }))
        .unwrap(),
    )
    .unwrap();
    let b = backend(root.path());
    let session = b.locate(ID).unwrap().unwrap();
    let transcript = b.transcript(&session, 10).unwrap();
    assert_eq!(transcript.turns.len(), 2);
    assert_eq!(transcript.turns[0].text, "with seq 1");
    assert_eq!(transcript.turns[1].text, "without seq");
}

#[test]
fn cos_source_truncation_is_not_silently_expanded() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("2026-12-05-aabb1234");
    fs::create_dir_all(path.join("messages")).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        path.join("meta.json"),
    )
    .unwrap();
    let record = serde_json::json!({
        "kind": "assistant_message", "messageId": "shortened", "seq": 2,
        "message": {"text": "only prefix", "chars": 999, "truncated": true},
        "time": 1796457601000_i64, "state": "final", "final": true
    });
    fs::write(
        path.join("messages/short.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    let backend = backend(root.path());
    let session = backend.locate(ID).unwrap().unwrap();
    let read = backend.transcript(&session, 10).unwrap();
    assert_eq!(read.turns.len(), 1);
    assert_eq!(read.turns[0].text, "only prefix");
    assert_eq!(read.turns[0].text_truncated, Some(true));
    assert_eq!(read.turns[0].text_chars, Some(999));
}

#[test]
fn cos_projects_genui_charts_writing_blocks_pua_tokens_and_references() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("2026-12-05-rich0001");
    fs::create_dir_all(path.join("messages")).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        path.join("meta.json"),
    )
    .unwrap();

    let chart_json = serde_json::json!({
        "charts_widget_v2": {
            "content": {
                "chartType": "bar",
                "meta": {"title": "Latency Comparison"},
                "xKey": "engine",
                "series": [{"dataKey": "ms", "label": "Latency (ms)"}],
                "data": [
                    {"engine": "Alpha", "ms": 12},
                    {"engine": "Beta", "ms": 27}
                ]
            }
        }
    });
    let unknown_widget = serde_json::json!({
        "timeline_widget_v1": {"steps": ["collect", "render"]}
    });
    let text = format!(
        "See \u{E200}url\u{E202}Docs\u{E202}https://example.test/docs\u{E201} about \u{E200}entity\u{E202}[\"tool\",\"Tapes\"]\u{E201}\u{E200}cite\u{E202}turn1search0\u{E201}.\n\n\u{E200}genui\u{E202}{chart_json}\u{E201}\n\n\u{E200}genui\u{E202}{unknown_widget}\u{E201}\n\n:::writing{{id=\"doc-1\" title=\"Summary Note\"}}\nDraft body line.\n:::"
    );
    let record = serde_json::json!({
        "kind": "assistant_message",
        "messageId": "msg-rich-1",
        "seq": 2,
        "time": 1796457601000_i64,
        "state": "final",
        "final": true,
        "message": {"text": text, "chars": text.chars().count(), "truncated": false},
        "renderedHtml": {
            "text": "<div class=\"recharts-wrapper\"><svg class=\"recharts-surface\" width=\"658\" height=\"300\" viewBox=\"0 0 658 300\"><text>Alpha</text><text>Beta</text></svg></div>",
            "chars": 150,
            "truncated": false
        },
        "references": [
            {
                "index": 1,
                "sources": [
                    {"title": "Docs", "url": "https://example.test/docs", "source": "example.test"}
                ]
            }
        ]
    });
    fs::write(
        path.join("messages/rich1.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();

    let b = backend(root.path());
    let session = b.locate(ID).unwrap().unwrap();
    let transcript = b.transcript(&session, 10).unwrap();
    assert_eq!(transcript.turns.len(), 1);
    let turn = &transcript.turns[0];
    assert!(
        !turn
            .text
            .chars()
            .any(|c| ('\u{E200}'..='\u{E20F}').contains(&c)),
        "raw PUA markers leaked into text: {}",
        turn.text
    );
    assert!(turn.text.contains("[Docs](https://example.test/docs)"));
    assert!(turn.text.contains("Tapes"));
    assert!(turn.text.contains("Latency Comparison"));
    assert!(turn.text.contains("Alpha"));
    assert!(turn.text.contains("timeline_widget_v1"));
    assert!(turn.text.contains("Draft body line."));
    // Recharts SVG in renderedHtml is NOT duplicated because charts_widget_v2 was already extracted.
    assert!(!turn.text.contains("```svg"));

    let kinds: Vec<&str> = transcript
        .artifacts
        .iter()
        .map(|artifact| artifact.kind.as_str())
        .collect();
    assert!(
        kinds.contains(&"chart"),
        "missing chart artifact: {kinds:?}"
    );
    assert!(
        kinds.contains(&"timeline_widget_v1"),
        "missing unknown genui artifact: {kinds:?}"
    );
    assert!(
        kinds.contains(&"writing-block"),
        "missing writing-block artifact: {kinds:?}"
    );
    assert!(
        kinds.contains(&"cos-citations"),
        "missing citations artifact: {kinds:?}"
    );
    assert!(
        !kinds.contains(&"svg"),
        "recharts SVG should not duplicate chart: {kinds:?}"
    );
    for artifact in &transcript.artifacts {
        let domain = &artifact.source.as_ref().unwrap().domain;
        assert!(
            domain.starts_with("cos-session:"),
            "artifact source domain was not stamped: {domain}"
        );
    }
    for part in &turn.parts {
        let domain = &part.record_ref().unwrap().domain;
        assert!(
            domain.starts_with("cos-session:"),
            "part record_ref domain was not stamped: {domain}"
        );
    }
}

#[test]
fn cos_extracts_rendered_html_svgs_deduplicates_fenced_and_skips_icons() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("2026-12-05-svg00001");
    fs::create_dir_all(path.join("messages")).unwrap();
    fs::copy(
        fixture_root().join("2026-12-05-aabb1234/meta.json"),
        path.join("meta.json"),
    )
    .unwrap();

    // 1. Message whose diagram lives ONLY in renderedHtml (percent-encoded data:image/svg+xml + base64 SVG
    //    + fallback Recharts SVG without charts_widget_v2 + UI chrome icons + embedded image card).
    let encoded_svg = "%3Csvg%20viewBox%3D%220%200%20340%20200%22%3E%3Crect%20width%3D%22340%22%20height%3D%22200%22/%3E%3Ctext%3ENode%20A%3C/text%3E%3Ctext%3ENode%20B%3C/text%3E%3C/svg%3E";
    let b64_raw = "<svg viewBox=\"0 0 240 120\"><circle cx=\"60\" cy=\"60\" r=\"40\"/><text>Ring</text><text>Core</text></svg>";
    let b64_svg = base64::engine::general_purpose::STANDARD.encode(b64_raw);
    let html_only = format!(
        "<svg class=\"Icon-X4VkKC\" width=\"20\" height=\"20\" viewBox=\"0 0 20 20\"><path d=\"M0 0\"/></svg>\
         <svg width=\"1em\" height=\"1em\" viewBox=\"0 0 24 24\"><path d=\"M1 1\"/></svg>\
         <img alt=\"Flow diagram\" data-d-component=\"svg\" src=\"data:image/svg+xml;charset=utf-8,{encoded_svg}\">\
         <img alt=\"\" data-d-component=\"svg\" src=\"data:image/svg+xml;base64,{b64_svg}\">\
         <div class=\"recharts-wrapper\"><svg class=\"recharts-surface\" width=\"640\" height=\"300\" viewBox=\"0 0 640 300\"><text>Q1</text><text>Q2</text></svg></div>\
         <div data-d-component=\"image\"><img src=\"https://images.openai.com/pic1.png\" alt=\"Sample chart\"></div>\
         <div data-d-component=\"image\"><img src=\"https://www.google.com/s2/favicons?domain=example.test\" alt=\"icon\"></div>"
    );
    let msg1 = serde_json::json!({
        "kind": "assistant_message",
        "messageId": "msg-html-svgs",
        "seq": 2,
        "time": 1796457601000_i64,
        "message": {"text": "Here are the diagrams.", "chars": 22, "truncated": false},
        "renderedHtml": {"text": html_only, "chars": html_only.len(), "truncated": true}
    });
    fs::write(
        path.join("messages/m1.json"),
        serde_json::to_vec(&msg1).unwrap(),
    )
    .unwrap();

    // 2. Message whose message.text ALREADY has the fenced SVG matching renderedHtml's data URI
    //    (including typographic minus normalization `-` vs U+2212).
    let fenced_text = "Diagram:\n\n```svg\n<svg viewBox=\"0 0 340 200\"><rect width=\"340\" height=\"200\"/><text>Input</text><text>-1</text></svg>\n```";
    let dup_uri = "%3Csvg%20font-family%3D%22sans%22%20viewBox%3D%220%200%20340%20200%22%3E%3Crect%20width%3D%22340%22%20height%3D%22200%22/%3E%3Ctext%3EInput%3C/text%3E%3Ctext%3E%E2%88%921%3C/text%3E%3C/svg%3E";
    let msg2 = serde_json::json!({
        "kind": "assistant_message",
        "messageId": "msg-dedup-svg",
        "seq": 3,
        "time": 1796457602000_i64,
        "message": {"text": fenced_text, "chars": fenced_text.len(), "truncated": false},
        "renderedHtml": {
            "text": format!("<img data-d-component=\"svg\" src=\"data:image/svg+xml;charset=utf-8,{dup_uri}\">"),
            "chars": 220,
            "truncated": false
        }
    });
    fs::write(
        path.join("messages/m2.json"),
        serde_json::to_vec(&msg2).unwrap(),
    )
    .unwrap();

    let b = backend(root.path());
    let session = b.locate(ID).unwrap().unwrap();
    let transcript = b.transcript(&session, 10).unwrap();
    assert_eq!(transcript.turns.len(), 2);

    // Turn 1: 3 distinct rendered SVGs appended (percent, base64, fallback recharts), 0 icons, 1 non-favicon image part.
    let t1 = &transcript.turns[0];
    assert_eq!(
        t1.text.matches("```svg").count(),
        3,
        "turn1 text: {}",
        t1.text
    );
    assert!(t1.text.contains("Flow diagram"));
    assert!(t1.text.contains("Node A"));
    assert!(t1.text.contains("Ring"));
    assert!(t1.text.contains("recharts-surface"));
    assert!(!t1.text.contains("Icon-X4VkKC"));
    let media_parts: Vec<&ContentPart> = t1
        .parts
        .iter()
        .filter(|part| matches!(part, ContentPart::MediaReference { .. }))
        .collect();
    assert_eq!(media_parts.len(), 1);
    if let ContentPart::MediaReference { reference, .. } = media_parts[0] {
        assert_eq!(
            reference.uri.as_deref(),
            Some("https://images.openai.com/pic1.png")
        );
        assert_eq!(reference.action.as_deref(), Some("Sample chart"));
    }

    // Turn 2: fenced SVG already present -> NOT duplicated in turn text, 1 svg artifact emitted.
    let t2 = &transcript.turns[1];
    assert_eq!(
        t2.text.matches("```svg").count(),
        1,
        "turn2 text: {}",
        t2.text
    );
    let t2_svgs = t2
        .parts
        .iter()
        .filter(|part| matches!(part, ContentPart::StructuredArtifact { native_kind, .. } if native_kind.contains("svg")))
        .count();
    assert_eq!(t2_svgs, 1);

    // Rendered HTML truncation was reported as an explicit gap.
    let read = transcript.read.unwrap();
    assert!(read
        .gaps
        .iter()
        .any(|gap| gap.reason == "messages/m1.json: rendered-html-truncated"));
}

#[test]
fn cos_parent_id_chain_reorders_inverted_multi_turn_session_with_native_image() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("2026-11-29-84eebefa");
    fs::create_dir_all(path.join("messages")).unwrap();
    const ID: &str = "6931f516-0000-8000-a000-000000000001";
    fs::write(
        path.join("meta.json"),
        serde_json::to_vec(&serde_json::json!({
            "conversationId": ID,
            "title": "Inverted seq chain",
            "startedAt": 1795687525000_i64,
            "updatedAt": 1795688734602_i64
        }))
        .unwrap(),
    )
    .unwrap();
    // Real COS observation pattern: all 3 user messages captured first (seq 8,9,10),
    // then all 3 assistant responses (seq 11,12,13), plus a native_image observed right after A1.
    let messages = [
        (
            "01_u1.json",
            serde_json::json!({
                "kind": "user_message", "messageId": "u1", "parentId": "root",
                "seq": 8, "contentSeq": 2, "origin": 2, "authoredAt": 1795687525000_i64,
                "message": {"text": "prompt one"}
            }),
        ),
        (
            "02_u2.json",
            serde_json::json!({
                "kind": "user_message", "messageId": "u2", "parentId": "a1",
                "seq": 9, "contentSeq": 4, "origin": 4, "authoredAt": 1795688374515_i64,
                "message": {"text": "prompt two"}
            }),
        ),
        (
            "03_u3.json",
            serde_json::json!({
                "kind": "user_message", "messageId": "u3", "parentId": "a2",
                "seq": 10, "contentSeq": 6, "origin": 6, "authoredAt": 1795688708055_i64,
                "message": {"text": "prompt three"}
            }),
        ),
        (
            "04_a1.json",
            serde_json::json!({
                "kind": "assistant_message", "messageId": "a1",
                "seq": 11, "contentSeq": 3, "origin": 3, "authoredAt": 1795687532275_i64,
                "message": {"text": "answer one"}
            }),
        ),
        (
            "05_img.json",
            serde_json::json!({
                "kind": "native_image", "messageId": "img1", "providerAssetId": "file_abc",
                "seq": 11, "time": 1795687533000_i64,
                "width": 800, "height": 600, "providerStatus": "ready"
            }),
        ),
        (
            "06_a2.json",
            serde_json::json!({
                "kind": "assistant_message", "messageId": "a2",
                "seq": 12, "contentSeq": 5, "origin": 5, "authoredAt": 1795688395341_i64,
                "message": {"text": "answer two"}
            }),
        ),
        (
            "07_a3.json",
            serde_json::json!({
                "kind": "assistant_message", "messageId": "a3",
                "seq": 13, "contentSeq": 7, "origin": 7, "authoredAt": 1795688734602_i64,
                "message": {"text": "answer three"}
            }),
        ),
    ];
    for (file, body) in messages {
        fs::write(
            path.join("messages").join(file),
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
    }

    let b = backend(root.path());
    let session = b.locate(ID).unwrap().unwrap();
    let transcript = b.transcript(&session, 100).unwrap();
    let texts: Vec<&str> = transcript
        .turns
        .iter()
        .map(|turn| turn.text.as_str())
        .collect();
    assert_eq!(texts.len(), 7, "{texts:?}");
    assert_eq!(texts[0], "prompt one");
    assert_eq!(texts[1], "answer one");
    assert_eq!(transcript.turns[2].kind, TurnKind::Tool);
    assert!(texts[2].contains("800x600"), "{}", texts[2]);
    assert_eq!(texts[3], "prompt two");
    assert_eq!(texts[4], "answer two");
    assert_eq!(texts[5], "prompt three");
    assert_eq!(texts[6], "answer three");
    assert_eq!(
        transcript
            .turns
            .iter()
            .map(|turn| turn.ordinal)
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4, 5, 6]
    );
    let read = transcript.read.as_ref().unwrap();
    assert!(
        read.projection_options
            .iter()
            .any(|option| option == "order=parent-chain"),
        "{:?}",
        read.projection_options
    );
    assert!(
        transcript
            .notes
            .iter()
            .any(|note| note.contains("parentId links")),
        "{:?}",
        transcript.notes
    );
    // Coverage gap belongs on truncation.source + read.gaps, never duplicated as a redundant note.
    assert!(
        !transcript
            .notes
            .iter()
            .any(|note| note.contains("explicit coverage gap")),
        "{:?}",
        transcript.notes
    );
}

#[test]
fn cos_parent_id_chain_falls_back_on_branches_interim_answers_and_authored_at_contradiction() {
    let write_case = |dir: &std::path::Path, id: &str, messages: &[(&str, serde_json::Value)]| {
        let session_dir = dir.join("2026-12-06-006f4611");
        fs::create_dir_all(session_dir.join("messages")).unwrap();
        fs::write(
            session_dir.join("meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "conversationId": id,
                "startedAt": 1796000000000_i64,
                "updatedAt": 1796000005000_i64
            }))
            .unwrap(),
        )
        .unwrap();
        for (name, body) in messages {
            fs::write(
                session_dir.join("messages").join(name),
                serde_json::to_vec(body).unwrap(),
            )
            .unwrap();
        }
        let b = backend(dir);
        let session = b.locate(id).unwrap().unwrap();
        b.transcript(&session, 100).unwrap()
    };

    // Case A: 2 root prompts (edited / branched) -> keep seq order and name why.
    let branched = tempfile::tempdir().unwrap();
    let t_branch = write_case(
        branched.path(),
        "branch-id",
        &[
            (
                "01.json",
                serde_json::json!({"kind": "user_message", "messageId": "u1", "parentId": "root", "seq": 1, "message": {"text": "first"}}),
            ),
            (
                "02.json",
                serde_json::json!({"kind": "user_message", "messageId": "u2", "parentId": "root", "seq": 2, "message": {"text": "edited root"}}),
            ),
            (
                "03.json",
                serde_json::json!({"kind": "assistant_message", "messageId": "a1", "seq": 3, "message": {"text": "reply"}}),
            ),
        ],
    );
    assert!(t_branch
        .read
        .as_ref()
        .unwrap()
        .projection_options
        .iter()
        .any(|opt| opt == "order=observation-seq"));
    assert!(
        t_branch
            .notes
            .iter()
            .any(|note| note.contains("2 root prompts")),
        "{:?}",
        t_branch.notes
    );
    assert_eq!(t_branch.turns[0].text, "first");
    assert_eq!(t_branch.turns[1].text, "edited root");

    // Case B: multiple unreferenced assistant answers -> keep seq order and name why.
    let interim = tempfile::tempdir().unwrap();
    let t_interim = write_case(
        interim.path(),
        "interim-id",
        &[
            (
                "01.json",
                serde_json::json!({"kind": "assistant_message", "messageId": "a1", "seq": 1, "message": {"text": "draft 1"}}),
            ),
            (
                "02.json",
                serde_json::json!({"kind": "assistant_message", "messageId": "a2", "seq": 2, "message": {"text": "draft 2"}}),
            ),
            (
                "03.json",
                serde_json::json!({"kind": "user_message", "messageId": "u1", "parentId": "root", "seq": 3, "message": {"text": "prompt"}}),
            ),
        ],
    );
    assert!(t_interim
        .read
        .as_ref()
        .unwrap()
        .projection_options
        .iter()
        .any(|opt| opt == "order=observation-seq"));
    assert!(
        t_interim
            .notes
            .iter()
            .any(|note| note.contains("2 unreferenced assistant answers")),
        "{:?}",
        t_interim.notes
    );
    assert_eq!(t_interim.turns[0].text, "draft 1");

    // Case C: authoredAt contradicts parentId chain -> keep seq order and name why.
    let bad_time = tempfile::tempdir().unwrap();
    let t_time = write_case(
        bad_time.path(),
        "bad-time-id",
        &[
            (
                "01.json",
                serde_json::json!({"kind": "assistant_message", "messageId": "a1", "seq": 1, "authoredAt": 1000, "message": {"text": "early answer"}}),
            ),
            (
                "02.json",
                serde_json::json!({"kind": "user_message", "messageId": "u1", "parentId": "root", "seq": 2, "authoredAt": 2000, "message": {"text": "later prompt"}}),
            ),
        ],
    );
    assert!(t_time
        .read
        .as_ref()
        .unwrap()
        .projection_options
        .iter()
        .any(|opt| opt == "order=observation-seq"));
    assert!(
        t_time
            .notes
            .iter()
            .any(|note| note.contains("authoredAt timestamps contradict")),
        "{:?}",
        t_time.notes
    );
    assert_eq!(t_time.turns[0].text, "early answer");
}
