//! Verify Antigravity identity and recovery via the same workset pickup uses.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agent_tapes_discovery::{Discovery, Harness, IdentityBasis, NativeStore, NativeStoreKind};
use serde_json::Value;

const ID: &str = "a0000000-0000-4000-8000-000000000001";
const OTHER: &str = "a0000000-0000-4000-8000-000000000002";
const PROFILE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn sqlite(path: &Path, sql: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut child = Command::new("sqlite3")
        .args(["-batch", "-bail", "-init", "/dev/null"])
        .arg(path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Option<Self> {
        if !Command::new("sqlite3")
            .arg("--version")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            eprintln!("skipping Antigravity fixture: sqlite3 is unavailable");
            return None;
        }
        let fixture = Self(tempfile::tempdir().unwrap());
        fs::create_dir(fixture.0.path().join("home")).unwrap();
        fixture.database(PROFILE, ID, ID);
        let profile = fixture.profile(PROFILE);
        let transcript = profile.join(format!("brain/{ID}/.system_generated/logs"));
        fs::create_dir_all(&transcript).unwrap();
        fs::write(
            transcript.join("transcript_full.jsonl"),
            include_bytes!("fixtures/antigravity/transcript_full.jsonl"),
        )
        .unwrap();
        fs::write(
            transcript.join("transcript.jsonl"),
            "mirror-must-not-appear",
        )
        .unwrap();
        fs::write(
            profile.join("antigravity-oauth-token"),
            "credential-sentinel",
        )
        .unwrap();
        sqlite(
            &fixture.0.path().join("userdata/statev2.sqlite"),
            &format!(
                "{}\n{}",
                include_str!("fixtures/t3/statev2.sql"),
                include_str!("fixtures/antigravity/state.sql"),
            ),
        );
        let codex = fixture.0.path().join("codex/sessions");
        fs::create_dir_all(&codex).unwrap();
        let filename = "rollout-2026-01-01T10-00-00-00000000-0000-0000-0000-000000000001.jsonl";
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/codex")
                .join(filename),
            codex.join(filename),
        )
        .unwrap();
        Some(fixture)
    }

    fn profile(&self, hash: &str) -> PathBuf {
        self.0
            .path()
            .join("userdata/providers/antigravity")
            .join(hash)
            .join("antigravity-acp")
    }

    fn database(&self, hash: &str, filename: &str, id: &str) -> PathBuf {
        let path = self
            .profile(hash)
            .join("conversations")
            .join(format!("{filename}.db"));
        sqlite(&path, &format!(
            "CREATE TABLE trajectory_meta (trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
             INSERT INTO trajectory_meta VALUES ('b0000000-0000-4000-8000-000000000001','{id}',4,17);"
        ));
        path
    }

    fn discovery(&self) -> Discovery {
        Discovery::new([NativeStore::antigravity(self.0.path())])
    }

    fn run(&self, args: &[&str]) -> Output {
        let root = self.0.path();
        Command::new(env!("CARGO_BIN_EXE_tapes"))
            .env("HOME", root.join("home"))
            .env("T3CODE_HOME", root)
            .env("CODEX_HOME", root.join("codex"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .env("PI_CODING_AGENT_SESSION_DIR", root.join("pi"))
            .env_remove("PI_SESSION_FILE")
            .env("XDG_DATA_HOME", root.join("data"))
            .env("TAPES_OFFLINE", "1")
            .args(args)
            .output()
            .unwrap()
    }
}

fn success(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap()
}

/// The native ID works through discovery, transcript reads and pickup.
/// A switched provider's messages and failures stay with its own recording.
#[test]
fn native_identity_recovers_a_pickup_by_id_and_preserves_switch_boundaries() {
    let Some(f) = Fixture::new() else { return };
    let identity = f.discovery().resolve(ID).unwrap();
    assert_eq!(identity.id(), ID);
    assert_eq!(identity.harness(), Harness::Antigravity);
    assert_eq!(identity.store_kind(), NativeStoreKind::AntigravityAcp);
    assert_eq!(identity.identity_basis(), Some(IdentityBasis::Database));
    assert_eq!(f.discovery().resolve("a000").unwrap(), identity);
    let shown = f.run(&["show", ID, "--harness", "antigravity", "--full", "--json"]);
    let text = success(&shown);
    let session: Value = serde_json::from_str(text).unwrap();
    assert_eq!(session["session"]["id"], ID);
    assert_eq!(session["session"]["model"]["id"], "gemini-4-neon");
    assert_eq!(session["session"]["model"]["variant"], "high");
    assert_eq!(
        session["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["role"] == "assistant")
            .unwrap()["model"],
        serde_json::json!({"id": "gemini-4-neon", "variant": "high"})
    );
    for expected in [
        "Check the sample workspace.",
        "The sample printed correctly.",
        "run_command",
        "Command output:",
        "The sample tool did not finish.",
        "Example provider quota exhausted",
        "T3 provider turn 4 interrupted",
        "RUNNING",
        "malformed-record",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }
    for excluded in [
        "Other provider failure",
        "credential-sentinel",
        "system-payload-must-not-appear",
        "mirror-must-not-appear",
    ] {
        assert!(!text.contains(excluded), "leaked {excluded}");
    }

    let linked = f.run(&["show", "t3-thread://v1/switch-thread", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(success(&linked)).unwrap()["session"]["id"],
        ID
    );
    assert!(String::from_utf8_lossy(&linked.stderr).contains("codex 00000000-"));
    let listed = f.run(&[
        "list",
        "--global",
        "--t3",
        "--harness",
        "antigravity",
        "--json",
    ]);
    let listing = success(&listed);
    assert!(listing.contains(ID) && listing.contains("switch-thread"));

    sqlite(&f.0.path().join("userdata/statev2.sqlite"),
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='pt-example-codex' WHERE thread_id='switch-thread'");
    let switched = f.run(&["show", "t3-thread://v1/switch-thread", "--json"]);
    assert_eq!(
        serde_json::from_str::<Value>(success(&switched)).unwrap()["session"]["id"],
        "00000000-0000-0000-0000-000000000001"
    );
    assert!(String::from_utf8_lossy(&switched.stderr).contains(ID));

    let bundle = f.0.path().join("bundle");
    let workset = f.run(&[
        "workset",
        ID,
        "--harness",
        "antigravity",
        "--bundle",
        bundle.to_str().unwrap(),
    ]);
    success(&workset);
    let manifest = bundle.join("workset.json");
    let frozen = fs::read_to_string(&manifest).unwrap();
    let workset: Value = serde_json::from_str(&frozen).unwrap();
    assert_eq!(workset["sources"][0]["session_id"], ID);
    assert_eq!(workset["sources"][0]["harness"], "antigravity");
    assert!(frozen.contains("Example provider quota exhausted"));
    let refs = f.0.path().join("refs.jsonl");
    fs::write(&refs, "{\"ref\":\"s0#0\",\"lane\":\"s0-0\"}\n").unwrap();
    let located = f.run(&[
        "locate",
        "--workset",
        bundle.to_str().unwrap(),
        "--refs",
        refs.to_str().unwrap(),
        "--text-bytes",
        "1024",
        "--json",
    ]);
    assert!(success(&located).contains("Check the sample workspace."));

    fs::remove_dir_all(f.0.path().join("codex")).unwrap();
    let antigravity_only = f.run(&["list", "--global"]);
    let listing = success(&antigravity_only);
    assert!(listing.contains(ID));
    assert!(listing.contains("gemini-4-neon (high)"));
    assert!(listing.contains("Unavailable: claude, codex, opencode, pi"));
    assert!(!listing.contains("No harnesses available."));
}

/// File names and T3 bindings alone cannot prove an identity, and a duplicate
/// profile must not win an exact lookup by traversal order.
#[test]
fn missing_corrupt_foreign_and_duplicate_evidence_does_not_select_a_recording() {
    let Some(f) = Fixture::new() else { return };
    assert!(f
        .discovery()
        .resolve(OTHER)
        .unwrap_err()
        .to_string()
        .contains("not found"));
    let path = f.database(PROFILE, OTHER, ID);
    assert!(f
        .discovery()
        .resolve(OTHER)
        .unwrap_err()
        .to_string()
        .contains("but records session"));
    fs::write(&path, "not a database").unwrap();
    assert!(f.discovery().resolve(OTHER).is_err());
    fs::remove_file(path).unwrap();
    f.database(PROFILE, OTHER, OTHER);
    assert!(f
        .discovery()
        .resolve("a000")
        .unwrap_err()
        .to_string()
        .contains("ambiguous"));
    let missing = f.run(&["show", OTHER, "--harness", "antigravity", "--json"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Antigravity transcript unavailable"));

    f.database(SECOND, ID, ID);
    let logs = format!("brain/{ID}/.system_generated/logs");
    let second_logs = f.profile(SECOND).join(&logs);
    fs::create_dir_all(&second_logs).unwrap();
    fs::copy(
        f.profile(PROFILE).join(&logs).join("transcript_full.jsonl"),
        second_logs.join("transcript_full.jsonl"),
    )
    .unwrap();
    let duplicate = f.run(&["show", ID, "--harness", "antigravity", "--json"]);
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("ambiguous"));
    assert!(f.discovery().resolve(ID).is_err());
    assert!(f.discovery().resolve("a000").is_err());

    fs::remove_file(f.profile(PROFILE).join(format!("conversations/{ID}.db"))).unwrap();
    fs::remove_file(f.profile(SECOND).join(format!("conversations/{ID}.db"))).unwrap();
    assert!(
        f.discovery().resolve(ID).is_err(),
        "a matching brain path is insufficient"
    );
    let orphan = f.run(&["show", "t3-thread://v1/switch-thread", "--json"]);
    assert!(
        !orphan.status.success(),
        "a T3 link is insufficient without the native database"
    );
}

/// A valid database reached through a redirected conversations directory
/// cannot corroborate the native profile, even when queried by its full ID.
#[test]
fn exact_discovery_rejects_a_symlinked_conversations_directory() {
    let Some(f) = Fixture::new() else { return };
    let conversations = f.profile(PROFILE).join("conversations");
    let external = f.0.path().join("redirected-databases");
    fs::rename(&conversations, &external).unwrap();
    std::os::unix::fs::symlink(&external, &conversations).unwrap();

    for query in [ID, "a000"] {
        let error = f.discovery().resolve(query).unwrap_err();
        assert!(error.to_string().contains("expected a native directory"));
    }
    let exact = f.run(&["show", ID, "--harness", "antigravity", "--json"]);
    assert!(!exact.status.success());
    assert!(String::from_utf8_lossy(&exact.stderr).contains("expected a native directory"));
}

/// A T3 child link resolves the independently recorded child, and a parent
/// workset includes that recording. The task ID alone cannot select either.
#[test]
fn detached_child_requires_exact_native_launch_provenance() {
    let Some(f) = Fixture::new() else { return };
    let child_db = f.database(PROFILE, OTHER, OTHER);
    let profile = f.profile(PROFILE);
    let child = profile.join(format!("brain/{OTHER}/.system_generated"));
    let descriptors = profile.join(format!("brain/{ID}/.system_generated/subagents"));
    fs::create_dir_all(child.join("messages")).unwrap();
    fs::create_dir_all(child.join("logs")).unwrap();
    fs::create_dir_all(&descriptors).unwrap();
    let descriptor = descriptors.join(format!("{OTHER}.json"));
    fs::write(
        descriptor,
        format!(r#"{{"conversationId":"{OTHER}","spawnStepIndex":4}}"#),
    )
    .unwrap();
    let launch = child.join("messages/launch.json");
    let launch_json = format!(
        r#"{{"sender":"{ID}","sourceMetadata":{{"tool":{{"conversationId":"{ID}","toolCall":{{"id":"call_123","name":"invoke_subagent"}}}}}}}}"#
    );
    fs::write(&launch, &launch_json).unwrap();
    fs::write(
        child.join("logs/transcript_full.jsonl"),
        include_bytes!("fixtures/antigravity/transcript_full.jsonl"),
    )
    .unwrap();
    let parent_db = profile.join(format!("conversations/{ID}.db"));
    sqlite(
        &parent_db,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (4,132,0,X'2A1D221B0A0863616C6C5F313233120F696E766F6B655F7375626167656E74');",
    );
    let state = f.0.path().join("userdata/statev2.sqlite");
    sqlite(
        &state,
        r#"UPDATE orchestration_v2_projection_provider_threads
           SET provider_instance_id='agy' WHERE provider_thread_id='pt-example-acp';
           CREATE TABLE orchestration_v2_projection_runs (
             run_id TEXT PRIMARY KEY, thread_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT
           );
           INSERT INTO orchestration_v2_projection_runs VALUES ('run-launch','switch-thread','pt-example-acp','agy');
           CREATE TABLE orchestration_v2_projection_run_attempts (
             thread_id TEXT, run_id TEXT, root_node_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT
           );
           INSERT INTO orchestration_v2_projection_run_attempts VALUES ('switch-thread','run-launch','node-parent','pt-example-acp','agy');
           INSERT INTO orchestration_v2_projection_threads
             (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             VALUES ('projected-child','p','Child','antigravity','m','i','2026-01-01','2026-01-10','{}');
           INSERT INTO orchestration_v2_projection_subagents
             (subagent_id, thread_id, run_id, parent_node_id, provider, child_thread_id, origin, status, updated_at, payload_json, driver, provider_instance_id)
             VALUES ('node-child','switch-thread','run-launch','node-parent','antigravity','projected-child','provider_native','completed','2026-01-10',
               '{"nativeTaskRef":{"driver":"antigravity","nativeId":"call_123","strength":"strong"}}','antigravity','agy');"#,
    );
    let link = ["show", "t3-thread://v1/projected-child", "--json"];
    let shown: Value = serde_json::from_str(success(&f.run(&link))).unwrap();
    assert_eq!(shown["session"]["id"], OTHER);

    let bundle = f.0.path().join("family");
    success(&f.run(&[
        "workset",
        ID,
        "--harness",
        "antigravity",
        "--bundle",
        bundle.to_str().unwrap(),
    ]));
    let manifest: Value =
        serde_json::from_slice(&fs::read(bundle.join("workset.json")).unwrap()).unwrap();
    assert_eq!(manifest["sources"][1]["session_id"], OTHER);
    assert_eq!(manifest["sources"][1]["role"], "child");

    fs::write(&launch, launch_json.replace("call_123", "call_456")).unwrap();
    assert!(!f.run(&link).status.success());
    fs::write(&launch, &launch_json).unwrap();
    sqlite(&parent_db, "UPDATE steps SET step_payload=X'00'");
    assert!(!f.run(&link).status.success());
    sqlite(&parent_db, "UPDATE steps SET step_payload=X'2A1D221B0A0863616C6C5F313233120F696E766F6B655F7375626167656E74'");
    assert!(f.run(&link).status.success());

    let duplicate = f.database(SECOND, OTHER, OTHER);
    assert!(!f.run(&link).status.success());
    fs::remove_file(child_db).unwrap();
    let cross_profile = f.run(&link);
    assert!(!cross_profile.status.success());
    assert!(String::from_utf8_lossy(&cross_profile.stderr).contains("different profile"));
    fs::remove_file(duplicate).unwrap();
    assert!(!f.run(&link).status.success());
    f.database(PROFILE, OTHER, OTHER);

    let hidden_parent = parent_db.with_extension("hidden");
    fs::rename(&parent_db, &hidden_parent).unwrap();
    assert!(!f.run(&link).status.success());
    fs::rename(&hidden_parent, &parent_db).unwrap();
    fs::write(child.join("messages/duplicate.json"), &launch_json).unwrap();
    assert!(!f.run(&link).status.success());
    fs::remove_file(child.join("messages/duplicate.json")).unwrap();

    sqlite(
        &state,
        "INSERT INTO orchestration_v2_projection_subagents
        SELECT 'second-projection',thread_id,run_id,parent_node_id,provider,provider_thread_id,
          child_thread_id,origin,status,started_at,completed_at,updated_at,payload_json,driver,
          provider_instance_id,completion_delivery_state
        FROM orchestration_v2_projection_subagents WHERE subagent_id='node-child'",
    );
    assert!(!f.run(&link).status.success());
    sqlite(
        &state,
        "DELETE FROM orchestration_v2_projection_subagents WHERE subagent_id='second-projection'",
    );

    sqlite(&state, "UPDATE orchestration_v2_projection_provider_threads SET driver='codex' WHERE provider_thread_id='pt-example-acp'");
    assert!(!f.run(&link).status.success());
    sqlite(&state, "UPDATE orchestration_v2_projection_provider_threads SET driver='antigravity' WHERE provider_thread_id='pt-example-acp'");
    sqlite(
        &state,
        "UPDATE orchestration_v2_projection_runs SET provider_instance_id='other'",
    );
    assert!(!f.run(&link).status.success());
    sqlite(
        &state,
        "UPDATE orchestration_v2_projection_runs SET provider_instance_id='agy'",
    );
    assert!(f.run(&link).status.success());
    sqlite(&state, "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='pt-example-codex' WHERE thread_id='switch-thread'");
    let switched = f.run(&link);
    assert!(
        switched.status.success(),
        "switched parent stderr: {}",
        String::from_utf8_lossy(&switched.stderr)
    );
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn encode_bytes_field(field: u64, payload: &[u8], out: &mut Vec<u8>) {
    encode_varint((field << 3) | 2, out);
    encode_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// First-party Antigravity usage accounting, workspace scoping (`--here`/`--project`),
/// list-price estimates, span splitting, `--native-store`, `tapes-parent`, and `self`.
#[test]
fn antigravity_usage_accounting_directory_scope_spans_pricing_and_self() {
    let Some(f) = Fixture::new() else { return };
    let workspace = f.0.path().join("sample-project");
    fs::create_dir_all(&workspace).unwrap();
    let workspace_uri = format!("file://{}", workspace.display());
    let mut meta_blob = Vec::new();
    encode_bytes_field(7, workspace_uri.as_bytes(), &mut meta_blob);

    let db_path = f.profile(PROFILE).join(format!("conversations/{ID}.db"));
    sqlite(
        &db_path,
        &format!(
            "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
             INSERT INTO trajectory_metadata_blob VALUES ('main', X'{}');",
            hex_upper(&meta_blob)
        ),
    );

    // 1. Existing fixture usage: two PLANNER_RESPONSE steps (160+201=361 in, 0 cr, 24+11=35 out)
    //    plus one malformed line => unreadable-record qualification, no native cost.
    let usage_out = f.run(&["usage", ID, "--harness", "antigravity", "--full", "--json"]);
    let usage: Value = serde_json::from_str(success(&usage_out)).unwrap();
    assert_eq!(usage["accounting"]["basis"], "summed-requests");
    assert_eq!(usage["accounting"]["coverage"], "session");
    assert_eq!(usage["tokens"]["input"], 361);
    assert_eq!(usage["tokens"]["cache_read"], 0);
    assert_eq!(usage["tokens"]["output"], 35);
    assert!(usage["cost"].is_null());
    assert_eq!(usage["disjoint"]["convention"]["input"], "excludes-cache");
    assert_eq!(
        usage["disjoint"]["convention"]["output"],
        "includes-reasoning"
    );
    assert_eq!(usage["disjoint"]["uncached_input"], 361);
    assert_eq!(usage["disjoint"]["cache_read"], 0);
    assert_eq!(usage["disjoint"]["output"], 35);
    assert_eq!(usage["by_model"][0]["model"], "gemini-4-neon");
    assert_eq!(usage["by_model"][0]["variant"], "high");
    assert_eq!(usage["by_model"][0]["request_count"], 2);
    assert_eq!(
        usage["session"]["directory"],
        workspace.display().to_string()
    );
    assert!(usage["measurement_completeness"]["input"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "unreadable-record"));

    // 2. Scoped `--project` listing includes sessions in the matching workspace
    //    and excludes sessions in other workspaces.
    let listed = f.run(&[
        "list",
        "--project",
        workspace.to_str().unwrap(),
        "--harness",
        "antigravity",
        "--json",
    ]);
    let listed_json: Value = serde_json::from_str(success(&listed)).unwrap();
    assert_eq!(listed_json["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed_json["sessions"][0]["id"], ID);

    let other_workspace = f.0.path().join("workspace-other");
    fs::create_dir_all(&other_workspace).unwrap();
    let excluded = f.run(&[
        "list",
        "--project",
        other_workspace.to_str().unwrap(),
        "--harness",
        "antigravity",
        "--json",
    ]);
    let excluded_json: Value = serde_json::from_str(success(&excluded)).unwrap();
    assert_eq!(excluded_json["sessions"].as_array().unwrap().len(), 0);

    // 3. `--native-store antigravity --native-root <T3_HOME>` reads explicit store cleanly.
    let native_out = f.run(&[
        "list",
        "--native-store",
        "antigravity",
        "--native-root",
        f.0.path().to_str().unwrap(),
        "--json",
    ]);
    let native_json: Value = serde_json::from_str(success(&native_out)).unwrap();
    assert_eq!(native_json["sessions"][0]["id"], ID);
    assert_eq!(
        native_json["sessions"][0]["source"]["kind"],
        "explicit-native-store"
    );

    // 4. `self` resolves ANTIGRAVITY_CONVERSATION_ID.
    let self_out = Command::new(env!("CARGO_BIN_EXE_tapes"))
        .env("HOME", f.0.path().join("home"))
        .env("T3CODE_HOME", f.0.path())
        .env("CODEX_HOME", f.0.path().join("codex"))
        .env("CLAUDE_CONFIG_DIR", f.0.path().join("claude"))
        .env("PI_CODING_AGENT_SESSION_DIR", f.0.path().join("pi"))
        .env_remove("PI_SESSION_FILE")
        .env("XDG_DATA_HOME", f.0.path().join("data"))
        .env("TAPES_OFFLINE", "1")
        .env_remove("CLAUDE_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("OPENCODE_SESSION")
        .env_remove("PI_SESSION_ID")
        .env("ANTIGRAVITY_CONVERSATION_ID", ID)
        .args(["show", "self", "--tail", "5", "--json"])
        .output()
        .unwrap();
    let self_json: Value = serde_json::from_str(success(&self_out)).unwrap();
    assert_eq!(self_json["session"]["id"], ID);

    // 5. Rich transcript: model switch, CHECKPOINT compaction (unattributed), duplicate step_index,
    //    stopped attempt, unrecognized usage, list-price estimate, and span split.
    let rich_id = OTHER;
    let rich_db = f.database(PROFILE, rich_id, rich_id);
    sqlite(
        &rich_db,
        &format!(
            "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
             INSERT INTO trajectory_metadata_blob VALUES ('main', X'{}');",
            hex_upper(&meta_blob)
        ),
    );
    let rich_logs = f
        .profile(PROFILE)
        .join(format!("brain/{rich_id}/.system_generated/logs"));
    fs::create_dir_all(&rich_logs).unwrap();
    let rich_lines = [
        format!(r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-01T10:00:02Z","content":"tapes-parent: antigravity:{ID}\nStart task."}}"#),
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:03Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300,"thinking":"step 1","content":"answer 1","tool_calls":[{"name":"read_file","args":{"Path":"a"}}]}"#.to_owned(),
        // Identical duplicate step_index must not double count.
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:03Z","model":"gemini-4-neon-high","input_tokens":1000,"cache_read_tokens":2000,"output_tokens":300,"thinking":"step 1","content":"answer 1","tool_calls":[{"name":"read_file","args":{"Path":"a"}}]}"#.to_owned(),
        // Model switch.
        r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:05Z","model":"gemini-4-neon-xhigh","input_tokens":500,"cache_read_tokens":3000,"output_tokens":200,"content":"answer 2"}"#.to_owned(),
        // Compaction CHECKPOINT (no model -> unattributed).
        r#"{"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-01-01T10:00:10Z","input_tokens":100,"cache_read_tokens":5000,"output_tokens":50,"content":"summary"}"#.to_owned(),
    ];
    fs::write(
        rich_logs.join("transcript_full.jsonl"),
        rich_lines.join("\n") + "\n",
    )
    .unwrap();

    let prices_file = f.0.path().join("prices.toml");
    fs::write(
        &prices_file,
        r#"schema = "tapes-price-table/1"
currency = "USD"

[[models]]
id = "gemini-4-neon-high"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 1.0, cache_read = 0.1, cache_write_5m = 1.0, cache_write_1h = 1.0, output = 2.0 }

[[models]]
id = "gemini-4-neon-xhigh"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 2.0, cache_read = 0.2, cache_write_5m = 2.0, cache_write_1h = 2.0, output = 4.0 }
"#,
    )
    .unwrap();

    let base_prices_file = f.0.path().join("base-prices.toml");
    fs::write(
        &base_prices_file,
        r#"schema = "tapes-price-table/1"
currency = "USD"

[[models]]
id = "gemini-4-neon"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 2.0, cache_read = 0.2, cache_write_5m = 2.0, cache_write_1h = 2.0, output = 4.0 }
"#,
    )
    .unwrap();

    // Effort-suffixed price rows with distinct per-effort rates continue to match
    // both whole sessions and spans.
    let rich_usage: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        rich_id,
        "--harness",
        "antigravity",
        "--full",
        "--prices",
        prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    // 1000 + 500 + 100 = 1600 in; 2000 + 3000 + 5000 = 10000 cr; 300 + 200 + 50 = 550 out.
    assert_eq!(rich_usage["tokens"]["input"], 1600);
    assert_eq!(rich_usage["tokens"]["cache_read"], 10000);
    assert_eq!(rich_usage["tokens"]["output"], 550);
    let by_model = rich_usage["by_model"].as_array().unwrap();
    assert_eq!(by_model.len(), 2);
    assert_eq!(by_model[0]["model"], "gemini-4-neon");
    assert_eq!(by_model[0]["variant"], "high");
    assert_eq!(by_model[1]["model"], "gemini-4-neon");
    assert_eq!(by_model[1]["variant"], "xhigh");
    assert_eq!(rich_usage["attribution"]["attributed"], 2);
    assert_eq!(rich_usage["attribution"]["unattributed"], 1);
    assert_eq!(
        rich_usage["attribution"]["unattributed_tokens"]["input"],
        100
    );
    assert_eq!(rich_usage["session"]["model"]["id"], "gemini-4-neon");
    assert_eq!(rich_usage["session"]["model"]["variant"], "xhigh");
    assert_eq!(rich_usage["session"]["model_observation"]["mixed"], true);
    assert_eq!(
        rich_usage["session"]["model_observation"]["attribution_uncertain"],
        true
    );
    let selections = rich_usage["session"]["model_selections"]
        .as_array()
        .unwrap();
    assert_eq!(selections.len(), 2);
    assert_eq!(
        selections[0]["model"],
        serde_json::json!({"id": "gemini-4-neon", "variant": "high"})
    );
    assert_eq!(
        selections[1]["model"],
        serde_json::json!({"id": "gemini-4-neon", "variant": "xhigh"})
    );
    assert!(rich_usage["cost"].is_null());
    // high: (1000*1.0 + 2000*0.1 + 300*2.0) / 1e6 = 0.0018 USD
    // xhigh: (500*2.0 + 3000*0.2 + 200*4.0) / 1e6 = 0.0024 USD
    // total attributed = 0.0042 USD; unattributed CHECKPOINT stays unpriced.
    let estimate_amount = rich_usage["list_price_estimate"]["amount"]
        .as_f64()
        .unwrap();
    assert!(
        (estimate_amount - 0.0042).abs() < 1e-9,
        "expected 0.0042, got {estimate_amount}"
    );
    assert!(
        rich_usage["list_price_estimate"]["measurement_completeness"]["uncached_input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "incomplete-attribution")
    );

    // Base-model price row fallback prices all variants of gemini-4-neon and still
    // withholds unattributed CHECKPOINT tokens.
    let rich_base_usage: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        rich_id,
        "--harness",
        "antigravity",
        "--full",
        "--prices",
        base_prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    // Attributed tokens (1500 in * 2.0 + 5000 cr * 0.2 + 500 out * 4.0) / 1e6 = 0.006 USD.
    let base_amount = rich_base_usage["list_price_estimate"]["amount"]
        .as_f64()
        .unwrap();
    assert!(
        (base_amount - 0.006).abs() < 1e-9,
        "expected 0.006, got {base_amount}"
    );
    assert!(
        rich_base_usage["list_price_estimate"]["measurement_completeness"]["uncached_input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "incomplete-attribution")
    );

    // Single-variant session (`ID`, gemini-4-neon-high) also prices against an
    // effort-suffixed-only table across `usage`, `show`, and `list`.
    let single_suffixed_usage: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        ID,
        "--harness",
        "antigravity",
        "--full",
        "--prices",
        prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    // 361 in * 1.0 + 35 out * 2.0 = 431 / 1e6 = 0.000431 USD.
    let single_amount = single_suffixed_usage["list_price_estimate"]["amount"]
        .as_f64()
        .unwrap();
    assert!(
        (single_amount - 0.000431).abs() < 1e-9,
        "expected 0.000431, got {single_amount}"
    );
    assert_eq!(
        single_suffixed_usage["list_price_estimate"]["models"][0]["id"],
        "gemini-4-neon-high"
    );
    let single_suffixed_show: Value = serde_json::from_str(success(&f.run(&[
        "show",
        ID,
        "--harness",
        "antigravity",
        "--prices",
        prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    assert!(
        (single_suffixed_show["session"]["list_price_estimate"]["amount"]
            .as_f64()
            .unwrap()
            - 0.000431)
            .abs()
            < 1e-9
    );

    // Span split selects only step 2 in [10:00:04Z, 10:00:08Z).
    for table in [&prices_file, &base_prices_file] {
        let span_out: Value = serde_json::from_str(success(&f.run(&[
            "usage",
            rich_id,
            "--harness",
            "antigravity",
            "--from",
            "2026-01-01T10:00:04Z",
            "--to",
            "2026-01-01T10:00:08Z",
            "--prices",
            table.to_str().unwrap(),
            "--json",
        ])))
        .unwrap();
        assert_eq!(span_out["tokens"]["input"], 500);
        assert_eq!(span_out["tokens"]["cache_read"], 3000);
        assert_eq!(span_out["tokens"]["output"], 200);
        assert_eq!(span_out["by_model"][0]["model"], "gemini-4-neon");
        assert_eq!(span_out["by_model"][0]["variant"], "xhigh");
        let span_amount = span_out["list_price_estimate"]["amount"].as_f64().unwrap();
        assert!(
            (span_amount - 0.0024).abs() < 1e-9,
            "expected 0.0024, got {span_amount}"
        );
        assert!(
            span_out["list_price_estimate"]["measurement_completeness"]["uncached_input"].is_null()
        );
        assert!(
            span_out["list_price_estimate"]["measurement_completeness"]["cache_read"].is_null()
        );
        assert!(span_out["list_price_estimate"]["measurement_completeness"]["output"].is_null());
    }

    // Checkpoint-only span [10:00:09Z, 10:00:11Z) holds only unattributed usage:
    // preserves session selection evidence while withholding list_price_estimate.
    for table in [&base_prices_file, &prices_file] {
        let checkpoint_span: Value = serde_json::from_str(success(&f.run(&[
            "usage",
            rich_id,
            "--harness",
            "antigravity",
            "--from",
            "2026-01-01T10:00:09Z",
            "--to",
            "2026-01-01T10:00:11Z",
            "--prices",
            table.to_str().unwrap(),
            "--json",
        ])))
        .unwrap();
        assert_eq!(checkpoint_span["tokens"]["input"], 100);
        assert_eq!(checkpoint_span["tokens"]["cache_read"], 5000);
        assert_eq!(checkpoint_span["tokens"]["output"], 50);
        assert!(checkpoint_span["by_model"].is_null());
        assert_eq!(checkpoint_span["attribution"]["attributed"], 0);
        assert_eq!(checkpoint_span["attribution"]["unattributed"], 1);
        assert_eq!(
            checkpoint_span["session"]["model_observation"]["attribution_uncertain"],
            true
        );
        assert_eq!(
            checkpoint_span["session"]["model_selections"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            checkpoint_span["list_price_estimate"].is_null(),
            "checkpoint-only span must not be priced as session model: {checkpoint_span:#}"
        );
    }

    // 6. Launch-parent marker links child `rich_id` into `ID`'s family.
    let family_out: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        ID,
        "--harness",
        "antigravity",
        "--family",
        "--json",
    ])))
    .unwrap();
    let family_sessions = family_out["sessions"].as_array().unwrap();
    assert_eq!(family_sessions.len(), 2, "{family_out:#}");
    assert_eq!(family_sessions[1]["id"], rich_id);
    assert_eq!(family_sessions[1]["link"], "launch-marker");
    assert_eq!(family_out["partitions"][0]["tokens"]["input"], 1961);
    assert_eq!(family_out["partitions"][0]["tokens"]["cache_read"], 10000);
    assert_eq!(family_out["partitions"][0]["tokens"]["output"], 585);

    // 7. `--native-store antigravity --native-root <T3_HOME>` isolates the store,
    //    and `--native-file` refuses cleanly.
    let native_list: Value = serde_json::from_str(success(
        &Command::new(env!("CARGO_BIN_EXE_tapes"))
            .args([
                "list",
                "--native-store",
                "antigravity",
                "--native-root",
                f.0.path().to_str().unwrap(),
                "--json",
            ])
            .env("HOME", f.0.path().join("other-home"))
            .env("T3_HOME", f.0.path().join("other-t3"))
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(native_list["sessions"].as_array().unwrap().len(), 2);

    let native_file_refusal = Command::new(env!("CARGO_BIN_EXE_tapes"))
        .args([
            "show",
            ID,
            "--native-store",
            "antigravity",
            "--native-root",
            f.0.path().to_str().unwrap(),
            "--native-file",
            rich_db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!native_file_refusal.status.success());
    let stderr = String::from_utf8_lossy(&native_file_refusal.stderr);
    assert!(stderr.contains("antigravity"), "{stderr}");
}

/// Recognized Antigravity trailing effort suffixes split into `Model { id, variant }`
/// across show, list, usage, pricing, and human output, while unsuffixed models
/// and degenerate edge cases keep `variant` absent.
#[test]
fn antigravity_splits_effort_suffixes_and_preserves_unsuffixed_models() {
    let Some(f) = Fixture::new() else { return };
    let multi_id = OTHER;
    let unsuffixed_id = "a0000000-0000-4000-8000-000000000003";
    f.database(PROFILE, multi_id, multi_id);
    f.database(PROFILE, unsuffixed_id, unsuffixed_id);

    let multi_logs = f
        .profile(PROFILE)
        .join(format!("brain/{multi_id}/.system_generated/logs"));
    fs::create_dir_all(&multi_logs).unwrap();
    let cases = [
        ("gemini-4-neon-low", "gemini-4-neon", Some("low")),
        ("gemini-4-neon-medium", "gemini-4-neon", Some("medium")),
        ("claude-opus-5-5-high", "claude-opus-5-5", Some("high")),
        ("gemini-4-neon-xhigh", "gemini-4-neon", Some("xhigh")),
        ("claude-opus-5-5-max", "claude-opus-5-5", Some("max")),
        ("gemini-flash-worker-agy", "gemini-flash-worker-agy", None),
        (
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator-neon",
            None,
        ),
        ("high", "high", None),
        ("-high", "-high", None),
    ];
    let mut lines = vec![
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-02T10:00:00Z","content":"Exercise effort variants."}"#.to_owned(),
    ];
    for (idx, (raw, _, _)) in cases.iter().enumerate() {
        let step = idx + 1;
        lines.push(format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-02T10:00:{step:02}Z","model":"{raw}","input_tokens":100,"cache_read_tokens":0,"output_tokens":50,"content":"reply {step}"}}"#
        ));
    }
    fs::write(
        multi_logs.join("transcript_full.jsonl"),
        lines.join("\n") + "\n",
    )
    .unwrap();

    let unsuffixed_logs = f
        .profile(PROFILE)
        .join(format!("brain/{unsuffixed_id}/.system_generated/logs"));
    fs::create_dir_all(&unsuffixed_logs).unwrap();
    fs::write(
        unsuffixed_logs.join("transcript_full.jsonl"),
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-02T11:00:00Z","content":"Run worker."}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-02T11:00:01Z","model":"gemini-flash-worker-agy","input_tokens":1000,"cache_read_tokens":0,"output_tokens":200,"content":"done"}"#,
            "\n",
        ),
    )
    .unwrap();

    // Bounded and streamed `show --json` agree on every split and unsuffixed selection.
    for full in [false, true] {
        let mut args = vec!["show", multi_id, "--harness", "antigravity", "--json"];
        if full {
            args.push("--full");
        }
        let shown: Value = serde_json::from_str(success(&f.run(&args))).unwrap();
        assert_eq!(shown["session"]["model"]["id"], "-high");
        assert!(shown["session"]["model"]["variant"].is_null());
        let selections = shown["session"]["model_selections"].as_array().unwrap();
        assert_eq!(selections.len(), cases.len());
        for (span, (_, expected_id, expected_variant)) in selections.iter().zip(&cases) {
            assert_eq!(span["model"]["id"], *expected_id);
            assert_eq!(span["model"]["variant"].as_str(), *expected_variant);
        }
        let assistant_turns: Vec<&Value> = shown["turns"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|turn| turn["role"] == "assistant")
            .collect();
        assert_eq!(assistant_turns.len(), cases.len());
        for (turn, (_, expected_id, expected_variant)) in assistant_turns.iter().zip(&cases) {
            assert_eq!(turn["model"]["id"], *expected_id);
            assert_eq!(turn["model"]["variant"].as_str(), *expected_variant);
        }
    }

    // `list` renders `id (variant)` for suffixed models and bare `id` for unsuffixed models,
    // and `--model` matches both forms.
    let list_out = f.run(&["list", "--global", "--harness", "antigravity"]);
    let list_human = success(&list_out);
    assert!(list_human.contains("gemini-4-neon (high)"), "{list_human}");
    assert!(
        list_human.contains("gemini-flash-worker-agy"),
        "{list_human}"
    );
    assert!(
        !list_human.contains("gemini-flash-worker-agy ("),
        "{list_human}"
    );

    let filtered_suffixed: Value = serde_json::from_str(success(&f.run(&[
        "list",
        "--global",
        "--harness",
        "antigravity",
        "--model",
        "gemini-4-neon (high)",
        "--json",
    ])))
    .unwrap();
    assert_eq!(filtered_suffixed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_suffixed["sessions"][0]["id"], ID);

    let filtered_unsuffixed: Value = serde_json::from_str(success(&f.run(&[
        "list",
        "--global",
        "--harness",
        "antigravity",
        "--model",
        "gemini-flash-worker-agy",
        "--json",
    ])))
    .unwrap();
    assert_eq!(filtered_unsuffixed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_unsuffixed["sessions"][0]["id"], unsuffixed_id);
    assert!(filtered_unsuffixed["sessions"][0]["model"]["variant"].is_null());

    // `usage` separates variants in `by_model`, formats them in human output, and
    // applies variant-qualified row precedence (`<id>-<variant>` then `<id>#<variant>`)
    // before falling back to the base `<id>` row.
    let prices_file = f.0.path().join("multi-prices.toml");
    fs::write(
        &prices_file,
        r#"schema = "tapes-price-table/1"
currency = "USD"

[[models]]
id = "gemini-4-neon"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 1.0, cache_read = 0.1, cache_write_5m = 1.0, cache_write_1h = 1.0, output = 2.0 }

[[models]]
id = "gemini-4-neon-xhigh"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 3.0, cache_read = 0.3, cache_write_5m = 3.0, cache_write_1h = 3.0, output = 6.0 }

[[models]]
id = "claude-opus-5-5"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 5.0, cache_read = 0.5, cache_write_5m = 5.0, cache_write_1h = 5.0, output = 25.0 }

[[models]]
id = "claude-opus-5-5#max"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 10.0, cache_read = 1.0, cache_write_5m = 10.0, cache_write_1h = 10.0, output = 50.0 }

[[models]]
id = "gemini-flash-worker-agy"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 0.5, cache_read = 0.05, cache_write_5m = 0.5, cache_write_1h = 0.5, output = 1.0 }
"#,
    )
    .unwrap();

    let usage_json: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        multi_id,
        "--harness",
        "antigravity",
        "--full",
        "--prices",
        prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    let by_model = usage_json["by_model"].as_array().unwrap();
    assert_eq!(by_model.len(), cases.len());
    for (_, expected_id, expected_variant) in &cases {
        let entry = by_model
            .iter()
            .find(|row| {
                row["model"] == *expected_id && row["variant"].as_str() == *expected_variant
            })
            .unwrap_or_else(|| {
                panic!("missing by_model entry ({expected_id:?}, {expected_variant:?}) in {by_model:#?}")
            });
        assert_eq!(entry["request_count"], 1);
    }
    let neon_low = by_model
        .iter()
        .find(|row| row["model"] == "gemini-4-neon" && row["variant"] == "low")
        .unwrap();
    let neon_xhigh = by_model
        .iter()
        .find(|row| row["model"] == "gemini-4-neon" && row["variant"] == "xhigh")
        .unwrap();
    let opus_high = by_model
        .iter()
        .find(|row| row["model"] == "claude-opus-5-5" && row["variant"] == "high")
        .unwrap();
    let opus_max = by_model
        .iter()
        .find(|row| row["model"] == "claude-opus-5-5" && row["variant"] == "max")
        .unwrap();
    // Base fallback: (100*1 + 50*2) / 1e6 = 0.0002
    assert!((neon_low["list_price_estimate"]["amount"].as_f64().unwrap() - 0.0002).abs() < 1e-12);
    assert_eq!(
        neon_low["list_price_estimate"]["models"][0]["id"],
        "gemini-4-neon"
    );
    // Hyphen-qualified override wins over base: (100*3 + 50*6) / 1e6 = 0.0006
    assert!(
        (neon_xhigh["list_price_estimate"]["amount"]
            .as_f64()
            .unwrap()
            - 0.0006)
            .abs()
            < 1e-12
    );
    assert_eq!(
        neon_xhigh["list_price_estimate"]["models"][0]["id"],
        "gemini-4-neon-xhigh"
    );
    // Base fallback: (100*5 + 50*25) / 1e6 = 0.00175
    assert!((opus_high["list_price_estimate"]["amount"].as_f64().unwrap() - 0.00175).abs() < 1e-12);
    assert_eq!(
        opus_high["list_price_estimate"]["models"][0]["id"],
        "claude-opus-5-5"
    );
    // Hash-qualified override wins over base: (100*10 + 50*50) / 1e6 = 0.0035
    assert!((opus_max["list_price_estimate"]["amount"].as_f64().unwrap() - 0.0035).abs() < 1e-12);
    assert_eq!(
        opus_max["list_price_estimate"]["models"][0]["id"],
        "claude-opus-5-5#max"
    );

    let usage_human_out = f.run(&["usage", multi_id, "--harness", "antigravity", "--full"]);
    let usage_human = success(&usage_human_out);
    assert!(
        usage_human.contains("model gemini-4-neon (xhigh):"),
        "{usage_human}"
    );
    assert!(
        usage_human.contains("model claude-opus-5-5 (high):"),
        "{usage_human}"
    );
    assert!(
        usage_human.contains("model gemini-flash-worker-agy:"),
        "{usage_human}"
    );
}

/// A bare Antigravity model share (`variant: None`) must not consume requests
/// from an effort-suffixed share of the same base ID when pricing date-sensitive
/// `tapes-price-table/2` rows.
#[test]
fn antigravity_bare_and_variant_shares_price_dated_rows_without_crosstalk() {
    let Some(f) = Fixture::new() else { return };
    let dated_id = OTHER;
    f.database(PROFILE, dated_id, dated_id);
    let logs = f
        .profile(PROFILE)
        .join(format!("brain/{dated_id}/.system_generated/logs"));
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript_full.jsonl"),
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-01T10:00:00Z","content":"Run across price boundary."}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T12:00:00Z","model":"review-model","input_tokens":100,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0,"content":"day 1"}"#,
            "\n",
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-02T12:00:00Z","model":"review-model-high","input_tokens":100,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0,"content":"day 2"}"#,
            "\n",
        ),
    )
    .unwrap();

    let prices_file = f.0.path().join("dated-prices.toml");
    fs::write(
        &prices_file,
        r#"schema = "tapes-price-table/2"
currency = "USD"

[[models]]
id = "review-model"
effective = 2026-01-01
effective_until = 2026-01-02
source = "fixture"
per_million = { uncached_input = 1.0, cache_read = 0.0, cache_write_5m = 0.0, cache_write_1h = 0.0, output = 0.0 }

[[models]]
id = "review-model"
effective = 2026-01-02
effective_from = 2026-01-02
source = "fixture"
per_million = { uncached_input = 9.0, cache_read = 0.0, cache_write_5m = 0.0, cache_write_1h = 0.0, output = 0.0 }

[[models]]
id = "review-model-high"
effective = 2026-01-01
source = "fixture"
per_million = { uncached_input = 3.0, cache_read = 0.0, cache_write_5m = 0.0, cache_write_1h = 0.0, output = 0.0 }
"#,
    )
    .unwrap();

    let usage: Value = serde_json::from_str(success(&f.run(&[
        "usage",
        dated_id,
        "--harness",
        "antigravity",
        "--full",
        "--prices",
        prices_file.to_str().unwrap(),
        "--json",
    ])))
    .unwrap();

    // 100 * 1.0 / 1e6 (Jan 1 bare) + 100 * 3.0 / 1e6 (Jan 2 high) = 0.0004 USD exact.
    let estimate = &usage["list_price_estimate"];
    assert!(
        estimate["at_least"].is_null() && estimate["at_most"].is_null(),
        "expected exact amount, got bounds: {estimate:#}"
    );
    let amount = estimate["amount"].as_f64().unwrap();
    assert!(
        (amount - 0.0004).abs() < 1e-12,
        "got {amount}: {estimate:#}"
    );
    assert!(
        estimate["measurement_completeness"]["uncached_input"].is_null(),
        "unexpected uncached_input qualification: {estimate:#}"
    );

    let by_model = usage["by_model"].as_array().unwrap();
    assert_eq!(by_model.len(), 2);
    let bare = by_model
        .iter()
        .find(|row| row["model"] == "review-model" && row["variant"].is_null())
        .unwrap();
    let high = by_model
        .iter()
        .find(|row| row["model"] == "review-model" && row["variant"] == "high")
        .unwrap();
    assert!(
        (bare["list_price_estimate"]["amount"].as_f64().unwrap() - 0.0001).abs() < 1e-12,
        "{bare:#}"
    );
    assert!(
        bare["list_price_estimate"]["measurement_completeness"]["uncached_input"].is_null(),
        "{bare:#}"
    );
    assert!(
        (high["list_price_estimate"]["amount"].as_f64().unwrap() - 0.0003).abs() < 1e-12,
        "{high:#}"
    );
}

const CLI_ID: &str = "c0000000-0000-4000-8000-000000000001";
const CLI_CHILD: &str = "c0000000-0000-4000-8000-000000000002";

fn write_cli_session(
    cli_root: &Path,
    id: &str,
    workspace: Option<&Path>,
    transcript: &str,
) -> PathBuf {
    let db = cli_root.join("conversations").join(format!("{id}.db"));
    sqlite(
        &db,
        &format!(
            "CREATE TABLE trajectory_meta (trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
             INSERT INTO trajectory_meta VALUES ('d0000000-0000-4000-8000-000000000001','{id}',4,17);"
        ),
    );
    if let Some(workspace) = workspace {
        let uri = format!("file://{}", workspace.display());
        let mut inner = Vec::new();
        encode_bytes_field(1, uri.as_bytes(), &mut inner);
        let mut blob = Vec::new();
        encode_bytes_field(1, &inner, &mut blob);
        sqlite(
            &db,
            &format!(
                "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
                 INSERT INTO trajectory_metadata_blob VALUES ('main', X'{}');",
                hex_upper(&blob)
            ),
        );
    }
    let logs = cli_root.join(format!("brain/{id}/.system_generated/logs"));
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("transcript_full.jsonl"), transcript).unwrap();
    db
}

/// Standalone `agy` CLI recordings under `$HOME/.gemini/antigravity-cli` and
/// `$GEMINI_HOME/antigravity-cli` are discovered alongside T3 ACP recordings,
/// remain isolated from T3 state/notes, respect the T3 `GEMINI_HOME` guard,
/// work via `--native-store antigravity --native-root`, and refuse duplicates.
#[test]
fn standalone_antigravity_cli_store_coexists_with_t3_and_respects_env_guard() {
    let Some(f) = Fixture::new() else { return };
    let cli_root = f.0.path().join("home/.gemini/antigravity-cli");
    let workspace = f.0.path().join("cli-project");
    fs::create_dir_all(&workspace).unwrap();
    let transcript = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-02-01T12:00:00Z","content":"Reply with standalone OK."}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-02-01T12:00:01Z","model":"gemini-4-neon-low","input_tokens":500,"cache_read_tokens":100,"output_tokens":25,"content":"standalone-cli-sentinel"}"#,
        "\n",
    );
    write_cli_session(&cli_root, CLI_ID, Some(&workspace), transcript);

    // 1. Direct Discovery API distinguishes AntigravityAcp vs AntigravityCli.
    let discovery = Discovery::new([
        NativeStore::antigravity(f.0.path()),
        NativeStore::antigravity_cli(&cli_root),
    ]);
    let cli_identity = discovery.resolve(CLI_ID).unwrap();
    assert_eq!(cli_identity.id(), CLI_ID);
    assert_eq!(cli_identity.harness(), Harness::Antigravity);
    assert_eq!(cli_identity.store_kind(), NativeStoreKind::AntigravityCli);
    assert_eq!(cli_identity.identity_basis(), Some(IdentityBasis::Database));
    assert_eq!(discovery.resolve("c000").unwrap(), cli_identity);
    let t3_identity = discovery.resolve(ID).unwrap();
    assert_eq!(t3_identity.store_kind(), NativeStoreKind::AntigravityAcp);

    // 2. Installed CLI listing returns BOTH T3 ACP and standalone CLI sessions,
    //    even when running with T3's isolated GEMINI_HOME + AGY_ACP_FORCE_FILE_STORAGE!
    let t3_injected_gemini =
        f.0.path()
            .join("userdata/providers/antigravity")
            .join(PROFILE);
    let run_with_t3_env = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tapes"))
            .env("HOME", f.0.path().join("home"))
            .env("T3CODE_HOME", f.0.path())
            .env("GEMINI_HOME", &t3_injected_gemini)
            .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
            .env(
                "ANTIGRAVITY_APP_DATA_DIR",
                t3_injected_gemini.join("antigravity-acp"),
            )
            .env("CODEX_HOME", f.0.path().join("codex"))
            .env("CLAUDE_CONFIG_DIR", f.0.path().join("claude"))
            .env("PI_CODING_AGENT_SESSION_DIR", f.0.path().join("pi"))
            .env_remove("PI_SESSION_FILE")
            .env("XDG_DATA_HOME", f.0.path().join("data"))
            .env("TAPES_OFFLINE", "1")
            .args(args)
            .output()
            .unwrap()
    };

    let both: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "list",
        "--global",
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    let ids: Vec<&str> = both["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(ids.contains(&ID), "missing T3 session: {ids:?}");
    assert!(ids.contains(&CLI_ID), "missing CLI session: {ids:?}");

    // `--t3` keeps only T3-linked sessions and excludes standalone CLI sessions.
    let t3_only: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "list",
        "--global",
        "--t3",
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    let t3_ids: Vec<&str> = t3_only["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert_eq!(t3_ids, vec![ID]);

    // `--search` across both independent Antigravity stores matches cleanly without
    // emitting bogus duplicate-projection warnings.
    let searched: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "list",
        "--global",
        "--harness",
        "antigravity",
        "--search",
        "standalone-cli-sentinel",
        "--json",
    ])))
    .unwrap();
    assert_eq!(searched["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(searched["sessions"][0]["id"], CLI_ID);
    assert!(searched["unsearched"].as_array().is_none_or(Vec::is_empty));

    // `--project` scopes standalone CLI recordings via trajectory_metadata_blob.
    let scoped: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "list",
        "--project",
        workspace.to_str().unwrap(),
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    assert_eq!(scoped["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["sessions"][0]["id"], CLI_ID);

    // `show` and `capture` report antigravity-cli-transcript and attach no T3 turn notes.
    let shown: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "show",
        CLI_ID,
        "--harness",
        "antigravity",
        "--full",
        "--json",
    ])))
    .unwrap();
    assert_eq!(shown["session"]["id"], CLI_ID);
    assert_eq!(shown["session"]["model"]["id"], "gemini-4-neon");
    assert_eq!(shown["session"]["model"]["variant"], "low");
    assert_eq!(
        shown["session"]["source"]["representation"],
        "antigravity-cli-transcript"
    );
    assert!(shown["notes"].as_array().is_none_or(Vec::is_empty));

    let captured: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "capture",
        CLI_ID,
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    assert_eq!(captured["store_path_class"], "antigravity-cli-transcript");

    // 3. Clean `GEMINI_HOME` without T3 markers selects `$GEMINI_HOME/antigravity-cli`.
    let custom_gemini = f.0.path().join("custom-gemini");
    let custom_id = "c0000000-0000-4000-8000-000000000099";
    write_cli_session(
        &custom_gemini.join("antigravity-cli"),
        custom_id,
        None,
        transcript,
    );
    let custom_out = Command::new(env!("CARGO_BIN_EXE_tapes"))
        .env("HOME", f.0.path().join("home"))
        .env("T3CODE_HOME", f.0.path().join("absent-t3"))
        .env("GEMINI_HOME", &custom_gemini)
        .env_remove("AGY_ACP_FORCE_FILE_STORAGE")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .env("CODEX_HOME", f.0.path().join("absent-codex"))
        .env("CLAUDE_CONFIG_DIR", f.0.path().join("absent-claude"))
        .env("PI_CODING_AGENT_SESSION_DIR", f.0.path().join("absent-pi"))
        .env_remove("PI_SESSION_FILE")
        .env("XDG_DATA_HOME", f.0.path().join("absent-data"))
        .env("TAPES_OFFLINE", "1")
        .args(["list", "--global"])
        .output()
        .unwrap();
    let custom_text = success(&custom_out);
    assert!(custom_text.contains(custom_id), "{custom_text}");
    assert!(
        custom_text.contains("Unavailable: claude, codex, opencode, pi"),
        "standalone CLI store should make antigravity available: {custom_text}"
    );
    assert!(!custom_text.contains(CLI_ID));

    // 4. Explicit `--native-store antigravity --native-root` accepts both a direct
    //    `antigravity-cli` root and a `GEMINI_HOME` parent, and rejects mixed roots.
    for root in [&cli_root, &f.0.path().join("home/.gemini")] {
        let native: Value = serde_json::from_str(success(&run_with_t3_env(&[
            "list",
            "--native-store",
            "antigravity",
            "--native-root",
            root.to_str().unwrap(),
            "--json",
        ])))
        .unwrap();
        assert_eq!(native["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(native["sessions"][0]["id"], CLI_ID);
        assert_eq!(
            native["sessions"][0]["source"]["kind"],
            "explicit-native-store"
        );
    }

    let mixed_root = f.0.path().join("mixed-root");
    fs::create_dir_all(mixed_root.join("userdata/providers/antigravity")).unwrap();
    fs::create_dir_all(mixed_root.join("conversations")).unwrap();
    let mixed = run_with_t3_env(&[
        "list",
        "--native-store",
        "antigravity",
        "--native-root",
        mixed_root.to_str().unwrap(),
    ]);
    assert!(!mixed.status.success());
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("ambiguous Antigravity native root"));

    // 5. Detached child lineage works in standalone CLI stores too.
    let cli_parent_db = cli_root.join(format!("conversations/{CLI_ID}.db"));
    sqlite(
        &cli_parent_db,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (2,132,0,X'2A1D221B0A0863616C6C5F313233120F696E766F6B655F7375626167656E74');",
    );
    write_cli_session(&cli_root, CLI_CHILD, Some(&workspace), transcript);
    let subagents = cli_root.join(format!("brain/{CLI_ID}/.system_generated/subagents"));
    fs::create_dir_all(&subagents).unwrap();
    fs::write(
        subagents.join(format!("{CLI_CHILD}.json")),
        format!(r#"{{"conversationId":"{CLI_CHILD}","spawnStepIndex":2}}"#),
    )
    .unwrap();
    let child_inbox = cli_root.join(format!("brain/{CLI_CHILD}/.system_generated/messages"));
    fs::create_dir_all(&child_inbox).unwrap();
    fs::write(
        child_inbox.join("launch.json"),
        format!(
            r#"{{"sender":"{CLI_ID}","sourceMetadata":{{"tool":{{"conversationId":"{CLI_ID}","toolCall":{{"id":"call_123","name":"invoke_subagent"}}}}}}}}"#
        ),
    )
    .unwrap();
    let lineage: Value = serde_json::from_str(success(&run_with_t3_env(&[
        "lineage",
        CLI_ID,
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    assert_eq!(lineage["lineage"]["children"][0]["session_id"], CLI_CHILD);

    // 6. Symlinked standalone CLI conversations directory is refused.
    let symlink_cli = f.0.path().join("symlink-cli");
    fs::create_dir_all(&symlink_cli).unwrap();
    std::os::unix::fs::symlink(
        cli_root.join("conversations"),
        symlink_cli.join("conversations"),
    )
    .unwrap();
    let symlink_err = Discovery::new([NativeStore::antigravity_cli(&symlink_cli)])
        .resolve(CLI_ID)
        .unwrap_err();
    assert!(
        symlink_err
            .to_string()
            .contains("expected a native directory"),
        "{symlink_err}"
    );

    // 7. Duplicate session UUID across T3 ACP and standalone CLI refuses selection.
    write_cli_session(&cli_root, ID, None, transcript);
    let dup_err = discovery.resolve(ID).unwrap_err();
    assert!(dup_err.to_string().contains("ambiguous"), "{dup_err}");
    let dup_cli = run_with_t3_env(&["show", ID, "--harness", "antigravity", "--json"]);
    assert!(!dup_cli.status.success());
    assert!(
        String::from_utf8_lossy(&dup_cli.stderr).contains("ambiguous"),
        "{}",
        String::from_utf8_lossy(&dup_cli.stderr)
    );
}

fn encode_tool_call_step(call_id: &str, tool_name: &str) -> Vec<u8> {
    let mut call = Vec::new();
    encode_bytes_field(1, call_id.as_bytes(), &mut call);
    encode_bytes_field(2, tool_name.as_bytes(), &mut call);
    let mut metadata = Vec::new();
    encode_bytes_field(4, &call, &mut metadata);
    let mut step = Vec::new();
    encode_bytes_field(5, &metadata, &mut step);
    step
}

/// `tapes read` (and `Recording::from_session`) resolves Antigravity recordings
/// through their corroborated database, pages `transcript_full.jsonl` across
/// multi-part records, kinds, bounds, pending appends, oversized refusals,
/// T3 links, standalone CLI stores, and `--native-store antigravity`, while
/// rejecting symlinks and reporting deleted files on resume as `replaced`.
#[test]
fn antigravity_read_pages_positions_kinds_tools_and_stores() {
    use agent_tapes_core::backend::antigravity::AntigravityBackend;
    use agent_tapes_core::backend::Backend;
    use agent_tapes_core::recording::{Kind, Limits, Recording};
    use std::fs::OpenOptions;

    let Some(f) = Fixture::new() else { return };

    // 1. Filtered `--kind user,assistant` over installed T3 ACP discovery.
    let filtered: Value = serde_json::from_str(success(&f.run(&[
        "read",
        ID,
        "--head",
        "--kind",
        "user,assistant",
        "--json",
    ])))
    .unwrap();
    assert_eq!(filtered["schema"], "tapes-recording-page/1");
    assert_eq!(filtered["recording"], ID);
    assert_eq!(filtered["harness"], "antigravity");
    assert_eq!(filtered["malformed_records"], 1);
    let items = filtered["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{filtered}");
    assert_eq!(items[0]["kind"], "user");
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["text"], "Check the sample workspace.");
    assert_eq!(items[0]["ts"], "2026-01-01T10:00:00Z");
    assert_eq!(items[0]["native_id"], "0");
    assert_eq!(items[0]["message_id"], "0");
    assert!(items[0].get("parent_id").is_none());
    assert_eq!(items[1]["kind"], "assistant");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[1]["text"], "The sample printed correctly.");
    assert_eq!(items[1]["ts"], "2026-01-01T10:00:03Z");
    assert_eq!(items[1]["native_id"], "3");
    assert_eq!(items[1]["message_id"], "3");
    assert_eq!(
        items[1]["model"],
        serde_json::json!({"id": "gemini-4-neon", "variant": "high"})
    );

    // 2. Unfiltered `--head` exposes reasoning, tool calls, generic tool
    //    results (with normalized step status), and error notices, while
    //    declining SYSTEM_MESSAGE records.
    let all: Value =
        serde_json::from_str(success(&f.run(&["read", ID, "--head", "--json"]))).unwrap();
    let all_items = all["items"].as_array().unwrap();
    let kinds: Vec<&str> = all_items
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "user",
            "reasoning",
            "tool-call",
            "tool-result",
            "assistant",
            "tool-result",
            "notice",
            "tool-result",
        ],
        "{all}"
    );
    // Multi-part step 1 shares native_id & message_id and splits model effort.
    assert_eq!(all_items[1]["text"], "Inspect the example.");
    assert_eq!(all_items[1]["native_id"], "1");
    assert_eq!(all_items[1]["message_id"], "1");
    assert_eq!(all_items[2]["native_id"], "1");
    assert_eq!(all_items[2]["message_id"], "1");
    assert_eq!(all_items[2]["tool"]["name"], "run_command");
    assert_eq!(
        all_items[2]["tool"]["arguments"]["CommandLine"],
        "printf sample"
    );
    assert!(all_items[2]["tool"].get("status").is_none());
    assert!(all_items[2].get("call_id").is_none());
    assert_eq!(
        all_items[2]["model"],
        serde_json::json!({"id": "gemini-4-neon", "variant": "high"})
    );
    // Generic tool results map DONE/ERROR/RUNNING and keep full content.
    assert_eq!(all_items[3]["tool"]["status"], "completed");
    assert!(all_items[3]["tool"]["output"]
        .as_str()
        .unwrap()
        .contains("Command output:\nsample"));
    assert_eq!(all_items[3]["content"]["status"], "DONE");
    assert_eq!(all_items[5]["tool"]["status"], "failed");
    assert_eq!(all_items[6]["kind"], "notice");
    assert_eq!(all_items[6]["text"], "The sample tool did not finish.");
    assert_eq!(all_items[6]["native_id"], "4");
    assert_eq!(all_items[6]["message_id"], "4");
    assert_eq!(all_items[7]["tool"]["status"], "running");
    assert!(!all.to_string().contains("system-payload-must-not-appear"));

    // 3. Internal multi-part positions meet across `--before`, `--after`,
    //    `--from-offset`, and `--bound`.
    let tail2: Value =
        serde_json::from_str(success(&f.run(&["read", ID, "--items", "2", "--json"]))).unwrap();
    assert_eq!(tail2["items"][0]["kind"], "notice");
    assert_eq!(tail2["items"][1]["kind"], "tool-result");
    let before2: Value = serde_json::from_str(success(&f.run(&[
        "read",
        ID,
        "--before",
        tail2["start"].as_str().unwrap(),
        "--items",
        "2",
        "--json",
    ])))
    .unwrap();
    assert_eq!(before2["items"][0]["kind"], "assistant");
    assert_eq!(before2["items"][1]["kind"], "tool-result");
    let span: Value = serde_json::from_str(success(&f.run(&[
        "read",
        ID,
        "--from-offset",
        "0",
        "--bound",
        all_items[2]["start"].as_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    assert_eq!(span["stop"], "bound");
    assert_eq!(span["end"], all_items[2]["start"]);
    assert_eq!(span["items"].as_array().unwrap().len(), 2);

    // 4. Oversized refusal carries needed/start/end and allows skipping.
    let oversized_out = f.run(&["read", ID, "--head", "--bytes", "10", "--json"]);
    assert!(!oversized_out.status.success());
    let oversized: Value = serde_json::from_slice(&oversized_out.stdout).unwrap();
    assert_eq!(oversized["schema"], "tapes-recording-error/1");
    assert_eq!(oversized["refusal"]["kind"], "oversized");
    assert!(oversized["refusal"]["needed"].as_u64().unwrap() > 10);

    // 5. T3 thread link rewrites and reads Antigravity recordings.
    let via_t3: Value = serde_json::from_str(success(&f.run(&[
        "read",
        "t3-thread://v1/switch-thread",
        "--head",
        "--kind",
        "assistant",
        "--json",
    ])))
    .unwrap();
    assert_eq!(via_t3["recording"], ID);
    assert_eq!(via_t3["items"][0]["text"], "The sample printed correctly.");

    // 6. Library `Recording::from_session` works on Antigravity sessions.
    let session = AntigravityBackend::new(f.0.path())
        .locate(ID)
        .unwrap()
        .unwrap();
    let page = Recording::from_session(&session)
        .unwrap()
        .head(&Limits::default().with_kinds(vec![Kind::User, Kind::Assistant]))
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[1].text, "The sample printed correctly.");

    // 7. Pending uncommitted append defers until newline, then publishes once.
    let transcript_path = f.profile(PROFILE).join(format!(
        "brain/{ID}/.system_generated/logs/transcript_full.jsonl"
    ));
    let uncommitted = r#"{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T10:00:07Z","model":"gemini-4-neon-xhigh","content":"Appended after newline."}"#;
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&transcript_path)
            .unwrap();
        file.write_all(uncommitted.as_bytes()).unwrap();
    }
    let pending: Value = serde_json::from_str(success(&f.run(&[
        "read",
        ID,
        "--after",
        all["end"].as_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    assert!(pending["items"].as_array().unwrap().is_empty());
    assert_eq!(pending["pending_bytes"], uncommitted.len() as u64);
    assert_eq!(pending["stop"], "pending");
    {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&transcript_path)
            .unwrap();
        file.write_all(b"\n").unwrap();
    }
    let committed: Value = serde_json::from_str(success(&f.run(&[
        "read",
        ID,
        "--after",
        pending["end"].as_str().unwrap(),
        "--json",
    ])))
    .unwrap();
    assert_eq!(committed["items"][0]["text"], "Appended after newline.");
    assert_eq!(committed["items"][0]["model"]["variant"], "xhigh");

    // 8. Standalone `antigravity-cli` store works via installed discovery and
    //    via explicit `--native-store antigravity --native-root` (T3 home,
    //    direct CLI root, and GEMINI_HOME parent), while `--native-file` refuses.
    let cli_root = f.0.path().join("home/.gemini/antigravity-cli");
    let cli_transcript = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-02-01T12:00:00Z","content":"CLI user prompt."}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-02-01T12:00:01Z","model":"gemini-4-neon-low","content":"CLI assistant reply."}"#,
        "\n",
    );
    write_cli_session(&cli_root, CLI_ID, None, cli_transcript);
    let cli_installed: Value = serde_json::from_str(success(&f.run(&[
        "read",
        CLI_ID,
        "--head",
        "--kind",
        "user,assistant",
        "--json",
    ])))
    .unwrap();
    assert_eq!(cli_installed["recording"], CLI_ID);
    assert_eq!(cli_installed["items"][1]["text"], "CLI assistant reply.");
    for (root, target_id, expected_text) in [
        (f.0.path(), ID, "The sample printed correctly."),
        (&cli_root, CLI_ID, "CLI assistant reply."),
        (
            &f.0.path().join("home/.gemini"),
            CLI_ID,
            "CLI assistant reply.",
        ),
    ] {
        let explicit: Value = serde_json::from_str(success(&f.run(&[
            "read",
            target_id,
            "--native-store",
            "antigravity",
            "--native-root",
            root.to_str().unwrap(),
            "--head",
            "--kind",
            "assistant",
            "--json",
        ])))
        .unwrap();
        assert_eq!(explicit["items"][0]["text"], expected_text);
    }
    let bad_file = f.run(&[
        "read",
        CLI_ID,
        "--native-store",
        "antigravity",
        "--native-root",
        cli_root.to_str().unwrap(),
        "--native-file",
        transcript_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(!bad_file.status.success());
    let bad_file_json: Value = serde_json::from_slice(&bad_file.stdout).unwrap();
    assert_eq!(bad_file_json["refusal"]["kind"], "invalid-input");
    assert!(bad_file_json["refusal"]["reason"]
        .as_str()
        .unwrap()
        .contains("--native-file is unsupported for antigravity"));

    // 9. Deleting the transcript after obtaining a position reports `replaced`
    //    on resume, and a symlinked brain directory refuses as `unavailable`.
    fs::remove_file(&transcript_path).unwrap();
    let deleted = f.run(&[
        "read",
        ID,
        "--after",
        committed["end"].as_str().unwrap(),
        "--json",
    ]);
    assert!(!deleted.status.success());
    let deleted_json: Value = serde_json::from_slice(&deleted.stdout).unwrap();
    assert_eq!(deleted_json["refusal"]["kind"], "replaced");

    let brain_dir = cli_root.join("brain");
    let external_brain = f.0.path().join("external-brain");
    fs::rename(&brain_dir, &external_brain).unwrap();
    std::os::unix::fs::symlink(&external_brain, &brain_dir).unwrap();
    let symlinked = f.run(&["read", CLI_ID, "--json"]);
    assert!(!symlinked.status.success());
    let symlinked_json: Value = serde_json::from_slice(&symlinked.stdout).unwrap();
    assert_eq!(symlinked_json["refusal"]["kind"], "unavailable");
    assert!(symlinked_json["refusal"]["reason"]
        .as_str()
        .unwrap()
        .contains("not a native directory"));
}

/// Parallel `invoke_subagent` calls in one turn share the batch's trailing
/// `spawnStepIndex`. `stats`, `lineage`, `workset`, and projected T3 child
/// links corroborate every child within the contiguous `step_type = 132` batch
/// ending at `spawnStepIndex`, while rejecting cross-turn claims and corrupt
/// spawn anchors.
#[test]
fn parallel_detached_subagents_match_within_contiguous_spawn_batch() {
    let Some(f) = Fixture::new() else { return };
    let child_a = "a0000000-0000-4000-8000-000000000011";
    let child_b = "a0000000-0000-4000-8000-000000000012";
    let child_c = "a0000000-0000-4000-8000-000000000013";
    let rogue = "a0000000-0000-4000-8000-000000000014";
    let profile = f.profile(PROFILE);
    let descriptors = profile.join(format!("brain/{ID}/.system_generated/subagents"));
    fs::create_dir_all(&descriptors).unwrap();

    // Parent DB has an earlier turn invoke at idx 1, a non-132 planner step at
    // idx 2, and a 3-way parallel invoke batch at idx 3, 4, 5.
    let parent_db = profile.join(format!("conversations/{ID}.db"));
    sqlite(
        &parent_db,
        &format!(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);
             INSERT INTO steps VALUES (1,132,0,X'{}');
             INSERT INTO steps VALUES (2,15,0,X'01');
             INSERT INTO steps VALUES (3,132,0,X'{}');
             INSERT INTO steps VALUES (4,132,0,X'{}');
             INSERT INTO steps VALUES (5,132,0,X'{}');",
            hex_upper(&encode_tool_call_step("call_earlier", "invoke_subagent")),
            hex_upper(&encode_tool_call_step("call_par_1", "invoke_subagent")),
            hex_upper(&encode_tool_call_step("call_par_2", "invoke_subagent")),
            hex_upper(&encode_tool_call_step("call_par_3", "invoke_subagent")),
        ),
    );

    let add_child = |cid: &str, call_id: &str, spawn_step: u64| {
        f.database(PROFILE, cid, cid);
        let child_sys = profile.join(format!("brain/{cid}/.system_generated"));
        fs::create_dir_all(child_sys.join("messages")).unwrap();
        fs::create_dir_all(child_sys.join("logs")).unwrap();
        fs::write(
            child_sys.join("logs/transcript_full.jsonl"),
            include_bytes!("fixtures/antigravity/transcript_full.jsonl"),
        )
        .unwrap();
        fs::write(
            child_sys.join("messages/launch.json"),
            format!(
                r#"{{"sender":"{ID}","sourceMetadata":{{"tool":{{"conversationId":"{ID}","toolCall":{{"id":"{call_id}","name":"invoke_subagent"}}}}}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            descriptors.join(format!("{cid}.json")),
            format!(r#"{{"conversationId":"{cid}","spawnStepIndex":{spawn_step}}}"#),
        )
        .unwrap();
    };
    // All three parallel children record the batch's trailing index (5).
    add_child(child_a, "call_par_1", 5);
    add_child(child_b, "call_par_2", 5);
    add_child(child_c, "call_par_3", 5);

    // 1. `lineage`, `lineage --full`, `stats`, and `stats --full` all succeed
    //    and report all three children deterministically.
    for args in [
        vec!["lineage", ID, "--harness", "antigravity", "--json"],
        vec![
            "lineage",
            ID,
            "--harness",
            "antigravity",
            "--full",
            "--json",
        ],
    ] {
        let out: Value = serde_json::from_str(success(&f.run(&args))).unwrap();
        let ids: Vec<&str> = out["lineage"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![child_a, child_b, child_c], "{out}");
    }
    for args in [
        vec![
            "stats",
            ID,
            "--harness",
            "antigravity",
            "--offline",
            "--json",
        ],
        vec![
            "stats",
            ID,
            "--harness",
            "antigravity",
            "--full",
            "--offline",
            "--json",
        ],
    ] {
        let out: Value = serde_json::from_str(success(&f.run(&args))).unwrap();
        assert_eq!(out["lineage"]["children"], 3, "{out}");
        assert_eq!(out["lineage"]["resolved"], 3, "{out}");
    }

    // 2. `workset` includes the parent and all three parallel detached children.
    let bundle = f.0.path().join("parallel-workset");
    success(&f.run(&[
        "workset",
        ID,
        "--harness",
        "antigravity",
        "--bundle",
        bundle.to_str().unwrap(),
    ]));
    let manifest: Value =
        serde_json::from_slice(&fs::read(bundle.join("workset.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["sources"].as_array().unwrap().len(),
        4,
        "{manifest}"
    );

    // 3. Projected T3 child link for the earliest child (`idx = 3`,
    //    `spawnStepIndex = 5`) resolves for both `show` and `read`.
    let state = f.0.path().join("userdata/statev2.sqlite");
    sqlite(
        &state,
        r#"UPDATE orchestration_v2_projection_provider_threads
           SET provider_instance_id='agy' WHERE provider_thread_id='pt-example-acp';
           CREATE TABLE orchestration_v2_projection_runs (
             run_id TEXT PRIMARY KEY, thread_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT
           );
           INSERT INTO orchestration_v2_projection_runs VALUES ('run-par','switch-thread','pt-example-acp','agy');
           CREATE TABLE orchestration_v2_projection_run_attempts (
             thread_id TEXT, run_id TEXT, root_node_id TEXT, provider_thread_id TEXT, provider_instance_id TEXT
           );
           INSERT INTO orchestration_v2_projection_run_attempts VALUES ('switch-thread','run-par','node-par','pt-example-acp','agy');
           INSERT INTO orchestration_v2_projection_threads
             (thread_id, project_id, title, default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             VALUES ('projected-par-1','p','Parallel Child 1','antigravity','m','i','2026-01-01','2026-01-10','{}');
           INSERT INTO orchestration_v2_projection_subagents
             (subagent_id, thread_id, run_id, parent_node_id, provider, child_thread_id, origin, status, updated_at, payload_json, driver, provider_instance_id)
             VALUES ('node-par-1','switch-thread','run-par','node-par','antigravity','projected-par-1','provider_native','completed','2026-01-10',
               '{"nativeTaskRef":{"driver":"antigravity","nativeId":"call_par_1","strength":"strong"}}','antigravity','agy');"#,
    );
    let shown_child: Value = serde_json::from_str(success(&f.run(&[
        "show",
        "t3-thread://v1/projected-par-1",
        "--json",
    ])))
    .unwrap();
    assert_eq!(shown_child["session"]["id"], child_a);
    let read_child: Value = serde_json::from_str(success(&f.run(&[
        "read",
        "t3-thread://v1/projected-par-1",
        "--head",
        "--kind",
        "assistant",
        "--json",
    ])))
    .unwrap();
    assert_eq!(read_child["recording"], child_a);

    // 4. Negative: a child citing `call_earlier` (idx 1, separated from step 5
    //    by planner step 2) must NOT match across the turn boundary.
    add_child(rogue, "call_earlier", 5);
    let cross_turn = f.run(&["stats", ID, "--harness", "antigravity", "--offline"]);
    assert!(!cross_turn.status.success());
    assert!(
        String::from_utf8_lossy(&cross_turn.stderr)
            .contains("Antigravity child launch does not match the parent database spawn step"),
        "{}",
        String::from_utf8_lossy(&cross_turn.stderr)
    );
    fs::remove_file(descriptors.join(format!("{rogue}.json"))).unwrap();

    // 5. Negative: corrupting the anchor step `idx = 5` rejects the batch.
    sqlite(
        &parent_db,
        "UPDATE steps SET step_payload=X'00' WHERE idx=5;",
    );
    let corrupt_anchor = f.run(&["lineage", ID, "--harness", "antigravity"]);
    assert!(!corrupt_anchor.status.success());

    // 6. Parallel detached children also work in standalone `antigravity-cli` stores.
    let cli_root = f.0.path().join("home/.gemini/antigravity-cli");
    let cli_child_b = "c0000000-0000-4000-8000-000000000003";
    let transcript = include_str!("fixtures/antigravity/transcript_full.jsonl");
    let cli_parent_db = write_cli_session(&cli_root, CLI_ID, None, transcript);
    sqlite(
        &cli_parent_db,
        &format!(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);
             INSERT INTO steps VALUES (10,132,0,X'{}');
             INSERT INTO steps VALUES (11,132,0,X'{}');",
            hex_upper(&encode_tool_call_step("cli_call_1", "invoke_subagent")),
            hex_upper(&encode_tool_call_step("cli_call_2", "invoke_subagent")),
        ),
    );
    let cli_subs = cli_root.join(format!("brain/{CLI_ID}/.system_generated/subagents"));
    fs::create_dir_all(&cli_subs).unwrap();
    for (cid, call_id) in [(CLI_CHILD, "cli_call_1"), (cli_child_b, "cli_call_2")] {
        write_cli_session(&cli_root, cid, None, transcript);
        let inbox = cli_root.join(format!("brain/{cid}/.system_generated/messages"));
        fs::create_dir_all(&inbox).unwrap();
        fs::write(
            inbox.join("launch.json"),
            format!(
                r#"{{"sender":"{CLI_ID}","sourceMetadata":{{"tool":{{"conversationId":"{CLI_ID}","toolCall":{{"id":"{call_id}","name":"invoke_subagent"}}}}}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            cli_subs.join(format!("{cid}.json")),
            format!(r#"{{"conversationId":"{cid}","spawnStepIndex":11}}"#),
        )
        .unwrap();
    }
    let cli_stats: Value = serde_json::from_str(success(&f.run(&[
        "stats",
        CLI_ID,
        "--harness",
        "antigravity",
        "--offline",
        "--json",
    ])))
    .unwrap();
    assert_eq!(cli_stats["lineage"]["children"], 2, "{cli_stats}");
    assert_eq!(cli_stats["lineage"]["resolved"], 2, "{cli_stats}");
}

/// An Antigravity conversation database with zero rows in `steps` and no
/// `transcript_full.jsonl` is reported as a named unavailability in `list`
/// (exit 0) and as an explicit `conversation has no recorded steps` failure
/// in `show`, `read`, `events`, and `stats`; a step-bearing database missing
/// `transcript_full.jsonl` reports that distinct fact instead.
#[test]
fn zero_step_antigravity_database_reports_named_unavailability() {
    let Some(f) = Fixture::new() else { return };
    let empty_id = "a0000000-0000-4000-8000-000000000021";
    let missing_steps_id = "a0000000-0000-4000-8000-000000000022";

    let empty_db = f.database(PROFILE, empty_id, empty_id);
    sqlite(
        &empty_db,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);",
    );
    fs::create_dir_all(f.profile(PROFILE).join(format!("brain/{empty_id}/scratch"))).unwrap();

    let with_steps_db = f.database(PROFILE, missing_steps_id, missing_steps_id);
    sqlite(
        &with_steps_db,
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (0, 15, 0, X'01');",
    );

    // `list` exits 0 and explains both absent transcripts cleanly.
    let listed: Value = serde_json::from_str(success(&f.run(&[
        "list",
        "--global",
        "--harness",
        "antigravity",
        "--json",
    ])))
    .unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["id"], ID);
    let unreadable: Vec<&str> = listed["unreadable"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        unreadable.iter().any(|msg| msg.contains(empty_id)
            && msg.contains("Antigravity transcript unavailable")
            && msg.contains("conversation has no recorded steps")),
        "{unreadable:?}"
    );
    assert!(
        unreadable.iter().any(|msg| msg.contains(missing_steps_id)
            && msg.contains("Antigravity transcript unavailable")
            && msg.contains(
                "conversation database has recorded steps, but transcript_full.jsonl is absent"
            )),
        "{unreadable:?}"
    );

    // `read --json` returns structured `unavailable` refusal (never
    // `invalid recording identity header`) for both cases.
    for (sid, expected_phrase) in [
        (empty_id, "conversation has no recorded steps"),
        (
            missing_steps_id,
            "conversation database has recorded steps, but transcript_full.jsonl is absent",
        ),
    ] {
        let out = f.run(&["read", sid, "--json"]);
        assert!(!out.status.success());
        let err: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(err["schema"], "tapes-recording-error/1");
        assert_eq!(err["refusal"]["kind"], "unavailable");
        assert_eq!(err["retryable"], false);
        let reason = err["refusal"]["reason"].as_str().unwrap();
        assert!(
            reason.contains("Antigravity transcript unavailable"),
            "{err}"
        );
        assert!(reason.contains(expected_phrase), "{err}");
        assert!(
            !reason.contains("invalid recording identity header"),
            "{err}"
        );

        for cmd in [
            vec!["show", sid, "--harness", "antigravity", "--json"],
            vec!["events", sid, "--harness", "antigravity", "--json"],
            vec![
                "stats",
                sid,
                "--harness",
                "antigravity",
                "--offline",
                "--json",
            ],
        ] {
            let res = f.run(&cmd);
            assert!(!res.status.success(), "{cmd:?}");
            let stderr = String::from_utf8_lossy(&res.stderr);
            assert!(
                stderr.contains("Antigravity transcript unavailable"),
                "{stderr}"
            );
            assert!(stderr.contains(expected_phrase), "{stderr}");
        }
    }

    // Standalone `antigravity-cli` zero-step database reports the same fact.
    let cli_root = f.0.path().join("home/.gemini/antigravity-cli");
    let cli_empty_id = "c0000000-0000-4000-8000-000000000021";
    let cli_db = cli_root
        .join("conversations")
        .join(format!("{cli_empty_id}.db"));
    sqlite(
        &cli_db,
        &format!(
            "CREATE TABLE trajectory_meta (trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
             INSERT INTO trajectory_meta VALUES ('d0000000-0000-4000-8000-000000000021','{cli_empty_id}',4,17);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_format INTEGER, step_payload BLOB);"
        ),
    );
    let cli_read = f.run(&["read", cli_empty_id, "--json"]);
    assert!(!cli_read.status.success());
    let cli_err: Value = serde_json::from_slice(&cli_read.stdout).unwrap();
    assert_eq!(cli_err["refusal"]["kind"], "unavailable");
    assert!(cli_err["refusal"]["reason"]
        .as_str()
        .unwrap()
        .contains("conversation has no recorded steps"));
}

/// Sibling sweep: `show --full`, `events --full`, `export --full`, `usage --full`,
/// and `brief` all succeed on Antigravity T3 ACP and standalone CLI recordings.
#[test]
fn antigravity_full_commands_and_siblings_succeed_on_acp_and_cli_stores() {
    let Some(f) = Fixture::new() else { return };
    let cli_root = f.0.path().join("home/.gemini/antigravity-cli");
    write_cli_session(
        &cli_root,
        CLI_ID,
        None,
        include_str!("fixtures/antigravity/transcript_full.jsonl"),
    );

    for sid in [ID, CLI_ID] {
        let shown: Value = serde_json::from_str(success(&f.run(&[
            "show",
            sid,
            "--harness",
            "antigravity",
            "--full",
            "--only",
            "operator,assistant",
            "--offline",
            "--json",
        ])))
        .unwrap();
        assert_eq!(shown["truncated"], false);
        assert_eq!(shown["turns"].as_array().unwrap().len(), 2);

        let events: Value = serde_json::from_str(success(&f.run(&[
            "events",
            sid,
            "--harness",
            "antigravity",
            "--full",
            "--json",
        ])))
        .unwrap();
        assert_eq!(events["truncated"], false);
        let evs = events["events"].as_array().unwrap();
        assert!(evs
            .iter()
            .any(|e| e["kind"] == "tool-call" && e["name"] == "run_command"));
        assert!(evs.iter().any(|e| e["kind"] == "tool-result"));

        let usage: Value = serde_json::from_str(success(&f.run(&[
            "usage",
            sid,
            "--harness",
            "antigravity",
            "--full",
            "--offline",
            "--json",
        ])))
        .unwrap();
        assert_eq!(usage["session"]["id"], sid);

        let brief: Value = serde_json::from_str(success(&f.run(&[
            "brief",
            sid,
            "--harness",
            "antigravity",
            "--offline",
            "--json",
        ])))
        .unwrap();
        assert_eq!(brief["session"]["id"], sid);

        let bundle = f.0.path().join(format!("export-{sid}"));
        let export_out = f.run(&[
            "export",
            sid,
            "--harness",
            "antigravity",
            "--full",
            "--bundle",
            bundle.to_str().unwrap(),
        ]);
        let exported = success(&export_out);
        assert!(exported.contains(".context.md"));
        assert!(exported.contains(".json"));
        assert!(exported.contains(".trace.md"));
    }
}
