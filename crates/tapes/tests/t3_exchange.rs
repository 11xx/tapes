//! Synthetic SQLite fixture tests for `tapes exchange` (`tapes-exchange/1`)
//! and the native `tapes show --origin person` missing-origin note.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const ENV: &str = "11111111-2222-4333-8444-555555555555";
const CODEX_ID: &str = "72000000-0000-7000-8000-000000000001";
const PI_ID: &str = "73000000-0000-7000-8000-000000000001";

const BASE_SCHEMA: &str = r#"
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  default_provider TEXT NOT NULL,
  runtime_mode TEXT NOT NULL,
  interaction_mode TEXT NOT NULL,
  active_provider_thread_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  archived_at TEXT,
  deleted_at TEXT,
  payload_json TEXT NOT NULL
);
CREATE TABLE orchestration_v2_projection_provider_threads (
  provider_thread_id TEXT PRIMARY KEY,
  thread_id TEXT,
  owner_node_id TEXT,
  provider TEXT NOT NULL,
  provider_session_id TEXT,
  status TEXT NOT NULL,
  first_run_ordinal INTEGER,
  last_run_ordinal INTEGER,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  driver TEXT,
  provider_instance_id TEXT
);
CREATE TABLE orchestration_v2_projection_subagents (
  subagent_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  parent_node_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  provider_thread_id TEXT,
  child_thread_id TEXT,
  origin TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at TEXT,
  completed_at TEXT,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  driver TEXT,
  provider_instance_id TEXT
);
CREATE TABLE orchestration_v2_projection_messages (
  message_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  node_id TEXT,
  role TEXT NOT NULL,
  streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
  ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
CREATE TABLE orchestration_v2_projection_turn_items (
  turn_item_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  node_id TEXT,
  provider_thread_id TEXT,
  provider_turn_id TEXT,
  parent_item_id TEXT,
  ordinal INTEGER NOT NULL,
  type TEXT NOT NULL,
  status TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_turn_items_message_ordinal_idx
  ON orchestration_v2_projection_turn_items(
    thread_id, json_extract(payload_json, '$.messageId'), ordinal
  )
  WHERE type IN ('user_message', 'assistant_message') AND json_valid(payload_json);
"#;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new(sql: &str) -> Option<Self> {
        let present = Command::new("sqlite3")
            .arg("-version")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !present {
            eprintln!("skipping T3 exchange test: sqlite3 is absent from PATH");
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("t3/userdata");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(root.path().join("home")).unwrap();
        fs::write(state.join("environment-id"), format!("{ENV}\n")).unwrap();

        let db = state.join("statev2.sqlite");
        let mut sqlite = Command::new("sqlite3")
            .arg(&db)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        sqlite
            .stdin
            .take()
            .unwrap()
            .write_all(sql.as_bytes())
            .unwrap();
        let out = sqlite.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "sqlite3 fixture build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(Self { root })
    }

    fn install_origin_fixtures(&self) {
        let core_fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tapes-core/tests/fixtures/origin");
        let codex_dir = self.root.path().join("codex/sessions");
        fs::create_dir_all(&codex_dir).unwrap();
        for entry in fs::read_dir(core_fixtures.join("codex")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), codex_dir.join(entry.file_name())).unwrap();
        }
        let pi_dir = self.root.path().join("pi-sessions");
        fs::create_dir_all(&pi_dir).unwrap();
        for entry in fs::read_dir(core_fixtures.join("pi")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), pi_dir.join(entry.file_name())).unwrap();
        }
    }

    fn db_path(&self) -> PathBuf {
        self.root.path().join("t3/userdata/statev2.sqlite")
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tapes"));
        c.env("TAPES_OFFLINE", "1")
            .env("T3CODE_HOME", self.root.path().join("t3"))
            .env("HOME", self.root.path().join("home"))
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env(
                "PI_CODING_AGENT_SESSION_DIR",
                self.root.path().join("pi-sessions"),
            )
            .env("XDG_DATA_HOME", self.root.path().join("xdg"))
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_SESSION_FILE");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ok_json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn ok_text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn err_text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            !out.status.success(),
            "{args:?} unexpectedly succeeded: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

fn rich_thread_sql() -> String {
    let mut sql = String::from(BASE_SCHEMA);
    sql.push_str(r#"
INSERT INTO orchestration_v2_projection_threads VALUES
  ('thread-rich', 'proj-1', 'Multi-provider Rich Thread', 'antigravity', 'full-access', 'default', 'pt-agy', '2026-06-01T00:00:00.000Z', '2026-06-01T02:00:00.000Z', NULL, NULL, '{}'),
  ('thread-codex-origin', 'proj-1', 'Codex Origin Thread', 'codex', 'full-access', 'default', 'pt-codex-orig', '2026-06-01T00:00:00.000Z', '2026-06-01T01:00:00.000Z', NULL, NULL, '{}');

INSERT INTO orchestration_v2_projection_provider_threads
  (provider_thread_id, thread_id, provider, status, last_run_ordinal, updated_at, payload_json, driver) VALUES
  ('pt-claude', 'thread-rich', 'claudeAgent', 'idle', 10, '2026-06-01T00:30:00.000Z', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"claude-native-1","strength":"strong"}}', 'claudeAgent'),
  ('pt-codex', 'thread-rich', 'codex', 'idle', 20, '2026-06-01T01:00:00.000Z', '{"nativeThreadRef":{"driver":"codex","nativeId":"codex-native-2","strength":"strong"}}', 'codex'),
  ('pt-agy', 'thread-rich', 'antigravity', 'idle', 30, '2026-06-01T02:00:00.000Z', '{"nativeThreadRef":{"driver":"antigravity","nativeId":"agy-native-3","strength":"strong"}}', 'antigravity'),
  ('pt-codex-orig', 'thread-codex-origin', 'codex', 'idle', 1, '2026-06-01T01:00:00.000Z', '{"nativeThreadRef":{"driver":"codex","nativeId":"72000000-0000-7000-8000-000000000001","strength":"strong"}}', 'codex');

-- 10 classified operator prompts (m-op-01..m-op-10) interleaved with:
--   * user/server (must NOT be promoted to operator)
--   * agent/server with delegatedCompletion
--   * agent/mcp with senderThreadId
--   * agent/mcp with scheduledTaskId
--   * agent/provider with notification
--   * missing createdBy and null createdBy (must be unrecorded)
--   * invalid JSON payload (must be unrecorded + invalid_json)
--   * user/web WITH delegatedCompletion marker (must be other, NOT operator)
INSERT INTO orchestration_v2_projection_messages VALUES
  ('m-op-01', 'thread-rich', 'r1', 'n1', 'user', 0, '2026-06-01T00:01:00.000Z', '2026-06-01T00:01:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 1 from web"}'),
  ('m-as-01', 'thread-rich', 'r1', 'n1', 'assistant', 0, '2026-06-01T00:01:10.000Z', '2026-06-01T00:01:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 1"}'),

  ('m-op-02', 'thread-rich', 'r2', 'n2', 'user', 0, '2026-06-01T00:02:00.000Z', '2026-06-01T00:02:00.000Z', '{"createdBy":"user","creationSource":"mobile","text":"Prompt 2 from mobile"}'),
  ('m-as-02', 'thread-rich', 'r2', 'n2', 'assistant', 0, '2026-06-01T00:02:10.000Z', '2026-06-01T00:02:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 2"}'),

  ('m-user-srv', 'thread-rich', 'r2', 'n2', 'user', 0, '2026-06-01T00:02:30.000Z', '2026-06-01T00:02:30.000Z', '{"createdBy":"user","creationSource":"server","text":"Async answer injected by server"}'),
  ('m-as-srv', 'thread-rich', 'r2', 'n2', 'assistant', 0, '2026-06-01T00:02:40.000Z', '2026-06-01T00:02:40.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply after server answer"}'),

  ('m-op-03', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:00.000Z', '2026-06-01T00:03:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 3 with long snippet: alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma"}'),
  ('m-as-03', 'thread-rich', 'r3', 'n3', 'assistant', 0, '2026-06-01T00:03:10.000Z', '2026-06-01T00:03:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 3"}'),

  ('m-agent-dc', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:20.000Z', '2026-06-01T00:03:20.000Z', '{"createdBy":"agent","creationSource":"server","delegatedCompletion":{"taskIds":["t1"]},"text":"Delegated completion"}'),
  ('m-agent-mcp-send', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:25.000Z', '2026-06-01T00:03:25.000Z', '{"createdBy":"agent","creationSource":"mcp","senderThreadId":"peer-thread-1","text":"Peer message"}'),
  ('m-agent-mcp-sched', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:30.000Z', '2026-06-01T00:03:30.000Z', '{"createdBy":"agent","creationSource":"mcp","scheduledTaskId":"sched-1","text":"Scheduled wakeup"}'),
  ('m-agent-prov-notif', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:35.000Z', '2026-06-01T00:03:35.000Z', '{"createdBy":"agent","creationSource":"provider","notification":{"source":{"kind":"background_command"},"outcome":"failed"},"text":"Background command failed"}'),

  ('m-missing-cb', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:40.000Z', '2026-06-01T00:03:40.000Z', '{"creationSource":"web","text":"Legacy row without createdBy"}'),
  ('m-null-cb', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:41.000Z', '2026-06-01T00:03:41.000Z', '{"createdBy":null,"creationSource":"web","text":"Null createdBy"}'),
  ('m-bad-json', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:42.000Z', '2026-06-01T00:03:42.000Z', '{not valid json'),
  ('m-user-web-marked', 'thread-rich', 'r3', 'n3', 'user', 0, '2026-06-01T00:03:43.000Z', '2026-06-01T00:03:43.000Z', '{"createdBy":"user","creationSource":"web","delegatedCompletion":{"taskIds":["t2"]},"text":"Marked web row must not be operator"}'),

  ('m-op-04', 'thread-rich', 'r4', 'n4', 'user', 0, '2026-06-01T00:04:00.000Z', '2026-06-01T00:04:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 4"}'),
  ('m-as-04', 'thread-rich', 'r4', 'n4', 'assistant', 0, '2026-06-01T00:04:10.000Z', '2026-06-01T00:04:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 4"}'),

  ('m-op-05', 'thread-rich', 'r5', 'n5', 'user', 0, '2026-06-01T00:05:00.000Z', '2026-06-01T00:05:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 5"}'),
  ('m-as-05', 'thread-rich', 'r5', 'n5', 'assistant', 0, '2026-06-01T00:05:10.000Z', '2026-06-01T00:05:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 5"}'),

  ('m-op-06', 'thread-rich', 'r6', 'n6', 'user', 0, '2026-06-01T00:06:00.000Z', '2026-06-01T00:06:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 6 (Claude provider)"}'),
  ('m-as-06', 'thread-rich', 'r6', 'n6', 'assistant', 0, '2026-06-01T00:06:10.000Z', '2026-06-01T00:06:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 6 from Claude"}'),

  ('m-op-07', 'thread-rich', 'r7', 'n7', 'user', 0, '2026-06-01T00:07:00.000Z', '2026-06-01T00:07:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 7 (queued_turn on Codex)"}'),
  ('m-as-07', 'thread-rich', 'r7', 'n7', 'assistant', 0, '2026-06-01T00:07:10.000Z', '2026-06-01T00:07:10.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Reply 7 from Codex"}'),

  -- Prompt 8: steer immediately followed by a synthetic user-role row BEFORE any assistant reply.
  -- Deterministic pairing (no steer-walking): assistant MUST be None!
  ('m-op-08', 'thread-rich', 'r8', 'n8', 'user', 0, '2026-06-01T00:08:00.000Z', '2026-06-01T00:08:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 8 steer with no direct reply"}'),
  ('m-agent-intervening', 'thread-rich', 'r8', 'n8', 'user', 0, '2026-06-01T00:08:05.000Z', '2026-06-01T00:08:05.000Z', '{"createdBy":"agent","creationSource":"server","delegatedCompletion":{"taskIds":["t3"]},"text":"Intervening completion"}'),
  ('m-as-after-intervening', 'thread-rich', 'r8', 'n8', 'assistant', 0, '2026-06-01T00:08:15.000Z', '2026-06-01T00:08:15.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Assistant reply AFTER intervening user row must NOT pair with Prompt 8"}'),

  -- Prompt 9: promoted_queued_to_steer with TWO assistant messages before Prompt 10; closing (second) reply must pair!
  ('m-op-09', 'thread-rich', 'r9', 'n9', 'user', 0, '2026-06-01T00:09:00.000Z', '2026-06-01T00:09:00.000Z', '{"createdBy":"user","creationSource":"mobile","text":"Prompt 9 promoted steer — café 🚀"}'),
  ('m-as-09a', 'thread-rich', 'r9', 'n9', 'assistant', 0, '2026-06-01T00:09:05.000Z', '2026-06-01T00:09:05.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Intermediate assistant message 9a"}'),
  ('m-as-09b', 'thread-rich', 'r9', 'n9', 'assistant', 0, '2026-06-01T00:09:20.000Z', '2026-06-01T00:09:20.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Closing assistant reply 9b — résumé"}'),

  -- Prompt 10: turn_start on Antigravity with weak nativeItemRef on assistant reply
  ('m-op-10', 'thread-rich', 'r10', 'n10', 'user', 0, '2026-06-01T00:10:00.000Z', '2026-06-01T00:10:00.000Z', '{"createdBy":"user","creationSource":"web","text":"Prompt 10 final turn_start"}'),
  ('m-as-10', 'thread-rich', 'r10', 'n10', 'assistant', 0, '2026-06-01T00:10:30.000Z', '2026-06-01T00:10:30.000Z', '{"createdBy":"agent","creationSource":"provider","text":"Final closing assistant reply 10 from Antigravity"}');

INSERT INTO orchestration_v2_projection_turn_items VALUES
  ('ti-op-06', 'thread-rich', 'r6', 'n6', 'pt-claude', 'pturn-6', NULL, 10, 'user_message', 'completed', '2026-06-01T00:06:00.000Z', '{"messageId":"m-op-06","inputIntent":"turn_start","nativeItemRef":{"driver":"claudeAgent","nativeId":"msg_u6","strength":"strong"}}'),
  ('ti-as-06', 'thread-rich', 'r6', 'n6', 'pt-claude', 'pturn-6', NULL, 11, 'assistant_message', 'completed', '2026-06-01T00:06:10.000Z', '{"messageId":"m-as-06","nativeItemRef":{"driver":"claudeAgent","nativeId":"msg_a6","strength":"strong"}}'),
  ('ti-op-07', 'thread-rich', 'r7', 'n7', 'pt-codex', 'pturn-7', NULL, 20, 'user_message', 'completed', '2026-06-01T00:07:00.000Z', '{"messageId":"m-op-07","inputIntent":"queued_turn","nativeItemRef":null}'),
  ('ti-as-07', 'thread-rich', 'r7', 'n7', 'pt-codex', 'pturn-7', NULL, 21, 'assistant_message', 'completed', '2026-06-01T00:07:10.000Z', '{"messageId":"m-as-07","nativeItemRef":null}'),
  ('ti-op-08', 'thread-rich', 'r8', 'n8', 'pt-agy', 'pturn-8', NULL, 30, 'user_message', 'completed', '2026-06-01T00:08:00.000Z', '{"messageId":"m-op-08","inputIntent":"steer","nativeItemRef":null}'),
  ('ti-op-09', 'thread-rich', 'r9', 'n9', 'pt-agy', 'pturn-9', NULL, 40, 'user_message', 'completed', '2026-06-01T00:09:00.000Z', '{"messageId":"m-op-09","inputIntent":"promoted_queued_to_steer","nativeItemRef":null}'),
  ('ti-as-09b', 'thread-rich', 'r9', 'n9', 'pt-agy', 'pturn-9', NULL, 42, 'assistant_message', 'completed', '2026-06-01T00:09:20.000Z', '{"messageId":"m-as-09b","nativeItemRef":{"driver":"antigravity","nativeId":"agy:turn:9:assistant:step-2","strength":"weak"}}'),
  ('ti-op-10', 'thread-rich', 'r10', 'n10', 'pt-agy', 'pturn-10', NULL, 50, 'user_message', 'completed', '2026-06-01T00:10:00.000Z', '{"messageId":"m-op-10","inputIntent":"turn_start","nativeItemRef":null}'),
  ('ti-as-10', 'thread-rich', 'r10', 'n10', 'pt-agy', 'pturn-10', NULL, 51, 'assistant_message', 'completed', '2026-06-01T00:10:30.000Z', '{"messageId":"m-as-10","nativeItemRef":{"driver":"antigravity","nativeId":"agy:turn:10:assistant:step-5","strength":"weak"}}');
"#);
    sql
}

#[test]
fn exchange_default_window_classification_intents_pairing_and_index() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };

    // Accepts web link, app link v2/v1, and bare thread id.
    let v = f.ok_json(&[
        "exchange",
        &format!("http://127.0.0.1:3773/{ENV}/thread-rich"),
        "--json",
    ]);
    assert_eq!(v["schema"], "tapes-exchange/1");
    assert_eq!(v["basis"], "t3-projection");
    assert!(v["read_at"].as_str().is_some());
    assert_eq!(v["database"], f.db_path().to_str().unwrap());
    let caveat = v["caveat"].as_str().unwrap();
    assert!(caveat.contains("mutable host read model"), "{caveat}");
    assert!(
        caveat.contains("tapes show agy-native-3 --harness antigravity --turns"),
        "{caveat}"
    );
    assert_eq!(
        v["native_command"],
        "tapes show agy-native-3 --harness antigravity --turns 0..10"
    );

    // Multi-provider thread metadata: active provider first, all 3 preserved.
    let providers = v["thread"]["native_sessions"].as_array().unwrap();
    assert_eq!(providers.len(), 3);
    assert_eq!(providers[0]["driver"], "antigravity");
    assert_eq!(providers[0]["active"], true);
    assert_eq!(providers[1]["driver"], "codex");
    assert_eq!(providers[1]["active"], false);
    assert_eq!(providers[2]["driver"], "claudeAgent");
    assert_eq!(providers[2]["active"], false);

    // Narrow Ballot 3a counts partition all 20 user-role messages.
    let c = &v["counts"];
    assert_eq!(c["operator"], 10);
    assert_eq!(c["user_server"], 1);
    assert_eq!(c["agent"], 5);
    assert_eq!(c["unrecorded"], 3); // missing createdBy + null createdBy + bad JSON
    assert_eq!(c["other"], 1); // user/web with delegatedCompletion marker
    assert_eq!(c["invalid_json"], 1);
    assert_eq!(c["user_role_messages"], 20);
    assert_eq!(
        c["operator"].as_u64().unwrap()
            + c["user_server"].as_u64().unwrap()
            + c["agent"].as_u64().unwrap()
            + c["unrecorded"].as_u64().unwrap()
            + c["other"].as_u64().unwrap(),
        c["user_role_messages"].as_u64().unwrap()
    );
    assert_eq!(c["user_role_by_origin"]["user/server"], 1);
    assert_eq!(c["user_role_by_origin"]["unrecorded/web"], 2);
    assert_eq!(c["user_role_by_origin"]["unrecorded/unrecorded"], 1);

    // 8-row compact operator-prompt index: last 8 of 10 (m-op-03..m-op-10) in ascending order.
    let idx = v["operator_index"].as_array().unwrap();
    assert_eq!(idx.len(), 8);
    assert_eq!(idx[0]["message_id"], "m-op-03");
    assert!(idx[0]["snippet"].as_str().unwrap().chars().count() <= 80);
    assert_eq!(idx[0]["snippet_truncated"], true);
    assert!(idx[0].get("input_intent").is_none()); // absent optional JSON field omitted
    assert_eq!(idx[3]["message_id"], "m-op-06");
    assert_eq!(idx[3]["input_intent"], "turn_start");
    assert_eq!(idx[4]["message_id"], "m-op-07");
    assert_eq!(idx[4]["input_intent"], "queued_turn");
    assert_eq!(idx[5]["message_id"], "m-op-08");
    assert_eq!(idx[5]["input_intent"], "steer");
    assert_eq!(idx[6]["message_id"], "m-op-09");
    assert_eq!(idx[6]["input_intent"], "promoted_queued_to_steer");
    assert_eq!(idx[7]["message_id"], "m-op-10");
    assert_eq!(idx[7]["input_intent"], "turn_start");

    // Default window: last 3 operator prompts (m-op-08, m-op-09, m-op-10).
    assert_eq!(v["window"]["prompts_requested"], 3);
    assert_eq!(v["window"]["prompts_returned"], 3);
    assert_eq!(v["window"]["operator_prompts_in_range"], 10);
    assert_eq!(v["window"]["omitted_before"], 7);
    assert_eq!(v["window"]["omitted_after"], 0);
    assert_eq!(v["truncated"], true);
    assert_eq!(v["truncation"]["window_omitted"], 7);

    let ex = v["exchanges"].as_array().unwrap();
    assert_eq!(ex.len(), 3);

    // Exchange 0 (m-op-08, steer): NO steer-walking past intervening synthetic user-role row -> assistant absent!
    assert_eq!(ex[0]["prompt"]["message_id"], "m-op-08");
    assert_eq!(ex[0]["prompt"]["classification"], "operator");
    assert_eq!(ex[0]["prompt"]["created_by"], "user");
    assert_eq!(ex[0]["prompt"]["creation_source"], "web");
    assert_eq!(ex[0]["prompt"]["input_intent"], "steer");
    assert!(ex[0]["prompt"].get("native_item_ref").is_none());
    assert!(ex[0].get("assistant").is_none());

    // Exchange 1 (m-op-09, promoted_queued_to_steer): paired with CLOSING assistant reply m-as-09b!
    assert_eq!(ex[1]["prompt"]["message_id"], "m-op-09");
    assert_eq!(ex[1]["prompt"]["creation_source"], "mobile");
    assert_eq!(ex[1]["prompt"]["input_intent"], "promoted_queued_to_steer");
    assert_eq!(ex[1]["assistant"]["message_id"], "m-as-09b");
    assert_eq!(
        ex[1]["assistant"]["native_item_ref"]["driver"],
        "antigravity"
    );
    assert_eq!(ex[1]["assistant"]["native_item_ref"]["strength"], "weak");

    // Exchange 2 (m-op-10, turn_start): paired with m-as-10.
    assert_eq!(ex[2]["prompt"]["message_id"], "m-op-10");
    assert_eq!(ex[2]["prompt"]["input_intent"], "turn_start");
    assert_eq!(ex[2]["assistant"]["message_id"], "m-as-10");

    // Human output carries caveat, index, counts, and deterministic pairing marker.
    let human = f.ok_text(&["exchange", "thread-rich"]);
    assert!(human.contains("mutable host read model"), "{human}");
    assert!(
        human.contains("Operator prompt index (last 8 of 10):"),
        "{human}"
    );
    assert!(
        human.contains("[assistant: none before next user-role message]"),
        "{human}"
    );
    assert!(human.contains("intent=promoted_queued_to_steer"), "{human}");
}

#[test]
fn exchange_prompts_from_to_and_multi_provider_refs() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };

    // --from <message_id> walks forward N prompts (covers Claude strong ref + Codex null ref + Antigravity).
    let forward = f.ok_json(&[
        "exchange",
        &format!("t3-thread://v2/{ENV}/thread-rich"),
        "--from",
        "m-op-06",
        "--prompts",
        "2",
        "--json",
    ]);
    assert_eq!(forward["window"]["operator_prompts_in_range"], 5);
    assert_eq!(forward["window"]["prompts_returned"], 2);
    assert_eq!(forward["window"]["omitted_before"], 0);
    assert_eq!(forward["window"]["omitted_after"], 3);
    let ex = forward["exchanges"].as_array().unwrap();
    assert_eq!(ex[0]["prompt"]["message_id"], "m-op-06");
    assert_eq!(ex[0]["prompt"]["native_item_ref"]["driver"], "claudeAgent");
    assert_eq!(ex[0]["prompt"]["native_item_ref"]["strength"], "strong");
    assert_eq!(ex[0]["assistant"]["message_id"], "m-as-06");
    assert_eq!(ex[0]["assistant"]["native_item_ref"]["strength"], "strong");
    assert_eq!(ex[1]["prompt"]["message_id"], "m-op-07");
    assert_eq!(ex[1]["prompt"]["input_intent"], "queued_turn");
    assert!(ex[1]["prompt"].get("native_item_ref").is_none()); // Codex has null nativeItemRef
    assert_eq!(ex[1]["assistant"]["message_id"], "m-as-07");
    assert!(ex[1]["assistant"].get("native_item_ref").is_none());

    // --from <ts> --to <ts> with RFC 3339 timestamps.
    let ranged = f.ok_json(&[
        "exchange",
        "t3-thread://v1/thread-rich",
        "--from",
        "2026-06-01T00:02:00Z",
        "--to",
        "2026-06-01T00:04:00+00:00",
        "--prompts",
        "10",
        "--json",
    ]);
    let ids: Vec<&str> = ranged["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["prompt"]["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["m-op-02", "m-op-03", "m-op-04"]);
    assert_eq!(ranged["truncated"], false);

    // --from after --to is refused.
    let err = f.err_text(&[
        "exchange",
        "thread-rich",
        "--from",
        "m-op-08",
        "--to",
        "m-op-04",
    ]);
    assert!(err.contains("is after --to"), "{err}");

    // Unknown --from value is refused.
    let err = f.err_text(&["exchange", "thread-rich", "--from", "not-a-msg-or-ts"]);
    assert!(err.contains("neither a message_id"), "{err}");
}

#[test]
fn exchange_turn_chars_and_max_bytes_truncation() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };

    // --turn-chars caps UTF-8 text cleanly and records original text_chars.
    let capped = f.ok_json(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "2",
        "--turn-chars",
        "12",
        "--json",
    ]);
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["truncation"]["turn_chars_truncated"], 4);
    let p0 = &capped["exchanges"][0]["prompt"];
    assert_eq!(p0["text"].as_str().unwrap().chars().count(), 12);
    assert_eq!(p0["text_truncated"], true);
    assert!(p0["text_chars"].as_u64().unwrap() > 12);

    let human_capped = f.ok_text(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "1",
        "--turn-chars",
        "10",
    ]);
    assert!(
        human_capped.contains("characters omitted]"),
        "{human_capped}"
    );

    // Tight --max-bytes forces budget capping / dropping with explicit truncation markers.
    let budgeted_out = f.run(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "10",
        "--max-bytes",
        "2048",
        "--json",
    ]);
    assert!(
        budgeted_out.status.success(),
        "{}",
        String::from_utf8_lossy(&budgeted_out.stderr)
    );
    let budgeted: Value = serde_json::from_slice(&budgeted_out.stdout).unwrap();
    assert_eq!(budgeted["truncated"], true);
    assert!(
        budgeted["truncation"]["max_bytes_capped"] == true
            || budgeted["truncation"]["max_bytes_exceeded"] == true,
        "{budgeted}"
    );
    if budgeted["truncation"].get("max_bytes_exceeded") != Some(&Value::Bool(true)) {
        assert!(
            budgeted_out.stdout.len() <= 2048 + 1,
            "JSON output {} exceeded 2048 bytes",
            budgeted_out.stdout.len()
        );
    }
}

#[test]
fn exchange_refuses_missing_columns_tables_unknown_thread_and_wrong_env() {
    // 1. Missing required column on orchestration_v2_projection_messages.
    let broken_col_sql = r#"
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY, title TEXT, default_provider TEXT,
  active_provider_thread_id TEXT, deleted_at TEXT, payload_json TEXT
);
CREATE TABLE orchestration_v2_projection_provider_threads (
  provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, last_run_ordinal INTEGER, payload_json TEXT
);
CREATE TABLE orchestration_v2_projection_messages (
  message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, created_at TEXT
);
CREATE TABLE orchestration_v2_projection_turn_items (
  turn_item_id TEXT PRIMARY KEY, thread_id TEXT, provider_thread_id TEXT,
  provider_turn_id TEXT, ordinal INTEGER, type TEXT, payload_json TEXT
);
"#;
    if let Some(f) = Fixture::new(broken_col_sql) {
        let err = f.err_text(&["exchange", "any-thread"]);
        assert!(
            err.contains("orchestration_v2_projection_messages") && err.contains("payload_json"),
            "{err}"
        );
    }

    // 2. Missing required table orchestration_v2_projection_turn_items.
    let broken_tbl_sql = r#"
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY, title TEXT, default_provider TEXT,
  active_provider_thread_id TEXT, deleted_at TEXT, payload_json TEXT
);
CREATE TABLE orchestration_v2_projection_provider_threads (
  provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, last_run_ordinal INTEGER, payload_json TEXT
);
CREATE TABLE orchestration_v2_projection_messages (
  message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, created_at TEXT, payload_json TEXT
);
"#;
    if let Some(f) = Fixture::new(broken_tbl_sql) {
        let err = f.err_text(&["exchange", "any-thread"]);
        assert!(
            err.contains("missing required table orchestration_v2_projection_turn_items"),
            "{err}"
        );
    }

    // 3. Unknown thread and wrong environment link on valid store.
    if let Some(f) = Fixture::new(&rich_thread_sql()) {
        let missing = f.err_text(&["exchange", "no-such-thread"]);
        assert!(
            missing.contains("T3 thread no-such-thread is not in the T3 store"),
            "{missing}"
        );
        let other_env = "99999999-0000-4000-8000-000000000000";
        let wrong_env = f.err_text(&["exchange", &format!("http://h/{other_env}/thread-rich")]);
        assert!(
            wrong_env.contains(other_env) && wrong_env.contains(ENV),
            "{wrong_env}"
        );
    }
}

#[test]
fn show_origin_person_stays_native_only_and_points_t3_sessions_to_exchange() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };
    f.install_origin_fixtures();

    let expected_link = format!("t3-thread://v2/{ENV}/thread-codex-origin");

    // 1. T3-mapped Codex session (2 native operator turns with origin=None):
    //    both bounded and --full, both human and --json, via native ID or T3 link!
    for full in [false, true] {
        for target in [CODEX_ID, expected_link.as_str()] {
            let mut json_args = vec![
                "show", target, "--only", "operator", "--origin", "person", "--json",
            ];
            if full {
                json_args.push("--full");
            }
            let shown = f.ok_json(&json_args);
            assert!(
                shown["turns"].as_array().unwrap().is_empty(),
                "native --origin person must stay strictly native-evidence-only ({target}, full={full})"
            );
            let notes: Vec<&str> = shown["notes"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(
                notes.iter().any(|n| n
                    .contains("2 operator turns carried no recorded native origin")
                    && n.contains(&format!("tapes exchange {expected_link}"))),
                "expected missing-origin + exchange pointer note, got {notes:?}"
            );

            let mut human_args = vec!["show", target, "--only", "operator", "--origin", "person"];
            if full {
                human_args.push("--full");
            }
            let human = f.ok_text(&human_args);
            assert!(
                human.contains("2 operator turns carried no recorded native origin"),
                "{human}"
            );
            assert!(
                human.contains(&format!("tapes exchange {expected_link}")),
                "{human}"
            );
        }
    }

    // 2. Non-T3 Codex session (T3 store absent): reports count without T3 exchange pointer.
    let out = f
        .cmd()
        .env("T3CODE_HOME", f.root.path().join("missing-t3"))
        .args([
            "show",
            CODEX_ID,
            "--harness",
            "codex",
            "--only",
            "operator",
            "--origin",
            "person",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let non_t3: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(non_t3["turns"].as_array().unwrap().is_empty());
    let notes: Vec<&str> = non_t3["notes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        notes.iter().any(
            |n| n.contains("2 operator turns carried no recorded native origin")
                && !n.contains("tapes exchange")
        ),
        "non-T3 session should not point to tapes exchange: {notes:?}"
    );

    // 3. Interactive Pi session with recorded native person origin keeps its turn and emits no missing-origin note.
    let pi_shown = f.ok_json(&[
        "show", PI_ID, "--only", "operator", "--origin", "person", "--json",
    ]);
    assert_eq!(pi_shown["turns"].as_array().unwrap().len(), 1);
    let pi_notes = pi_shown
        .get("notes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        !pi_notes
            .iter()
            .filter_map(Value::as_str)
            .any(|n| n.contains("carried no recorded native origin")),
        "{pi_notes:?}"
    );
}
