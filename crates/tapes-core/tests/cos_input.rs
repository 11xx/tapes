use std::fs;
use std::path::{Path, PathBuf};

use agent_tapes_core::backend::{Backend, Query};
use agent_tapes_core::evidence;
use agent_tapes_core::input::{InputBackend, InputFormat, InputOptions};
use agent_tapes_core::model::{EmptyTextTailReason, TurnKind};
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
    assert_eq!(transcript.turns.len(), 2);
    assert_eq!(transcript.turns[0].kind, TurnKind::Operator);
    assert_eq!(transcript.turns[0].text, "hello from user");
    assert_eq!(transcript.turns[1].kind, TurnKind::Assistant);
    assert_eq!(transcript.turns[1].text, "hello from assistant");
    assert_eq!(transcript.turns[1].native_id.as_deref(), Some("msg-a1"));
    assert_eq!(
        transcript.turns[1].ts.unwrap().timestamp_millis(),
        1796457590000
    );
    let read = transcript.read.unwrap();
    assert_eq!(read.records.len(), 2);
    assert_eq!(read.record_sha256.len(), 2);
    assert!(read
        .gaps
        .iter()
        .any(|gap| gap.reason.contains("observation-only")));
    assert!(read
        .gaps
        .iter()
        .any(|gap| gap.reason == "messages/ddd444.json: native-image-not-imported"));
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
