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
CREATE TABLE orchestration_v2_projection_runs (
  run_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  provider TEXT NOT NULL,
  provider_thread_id TEXT,
  status TEXT NOT NULL,
  requested_at TEXT NOT NULL,
  completed_at TEXT,
  payload_json TEXT NOT NULL,
  provider_instance_id TEXT
);
CREATE INDEX orchestration_v2_projection_runs_provider_thread_idx
  ON orchestration_v2_projection_runs(provider_thread_id);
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
  provider_instance_id TEXT,
  completion_delivery_state TEXT
);
CREATE INDEX orchestration_v2_projection_subagents_thread_idx
  ON orchestration_v2_projection_subagents(thread_id, started_at, subagent_id);
CREATE INDEX orchestration_v2_projection_subagents_child_thread_idx
  ON orchestration_v2_projection_subagents(child_thread_id);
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

    fn t3_store(&self) -> agent_tapes_core::t3::T3Store {
        agent_tapes_core::t3::T3Store::at(self.root.path().join("t3"))
    }

    fn exec_sql(&self, sql: &str) {
        let mut sqlite = Command::new("sqlite3")
            .arg(self.db_path())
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
            "sqlite3 exec_sql failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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

fn delegates_fixture_sql() -> String {
    let mut sql = rich_thread_sql();
    sql.push_str(r#"
-- Parent runs spanning all 3 provider sessions of thread-rich: pt-claude, pt-codex, pt-agy.
INSERT INTO orchestration_v2_projection_runs VALUES
  ('run-claude-1', 'thread-rich', 1, 'claudeAgent', 'pt-claude', 'completed', '2026-06-01T00:05:00.000Z', '2026-06-01T00:06:30.000Z', '{}', 'claudeAgent'),
  ('run-codex-2', 'thread-rich', 2, 'codex', 'pt-codex', 'completed', '2026-06-01T00:07:00.000Z', '2026-06-01T00:08:00.000Z', '{}', 'codex'),
  ('run-agy-3', 'thread-rich', 3, 'antigravity', 'pt-agy', 'running', '2026-06-01T00:09:00.000Z', NULL, '{}', 'antigravity_11xx');

-- Child threads in projection_threads (note: child-missing is intentionally absent!).
INSERT INTO orchestration_v2_projection_threads VALUES
  ('child-app-codex', 'proj-1', 'App-owned Codex Worker', 'codex', 'full-access', 'default', 'pt-child-codex-2', '2026-06-01T00:05:05.000Z', '2026-06-01T00:05:50.000Z', NULL, NULL, '{}'),
  ('child-native-claude', 'proj-1', 'Claude Native Subagent', 'claudeAgent', 'full-access', 'default', NULL, '2026-06-01T00:05:10.000Z', '2026-06-01T00:05:40.000Z', NULL, NULL, '{}'),
  ('child-native-codex', 'proj-1', 'Codex Native Subagent', 'codex', 'full-access', 'default', 'pt-child-native-codex', '2026-06-01T00:07:05.000Z', '2026-06-01T00:07:30.000Z', NULL, NULL, '{}'),
  ('child-app-deleted', 'proj-1', 'Deleted Antigravity Worker', 'antigravity', 'full-access', 'default', 'pt-child-agy-del', '2026-06-01T00:09:05.000Z', '2026-06-01T00:09:20.000Z', NULL, '2026-06-01T00:09:25.000Z', '{}'),
  ('child-custom-origin', 'proj-1', 'Custom Origin Child', 'pi', 'full-access', 'default', 'pt-child-pi', '2026-06-01T00:09:30.000Z', '2026-06-01T00:09:40.000Z', NULL, NULL, '{}');

-- Child provider threads (child-app-codex has 2 provider spans; active one must sort first).
INSERT INTO orchestration_v2_projection_provider_threads
  (provider_thread_id, thread_id, provider, status, last_run_ordinal, updated_at, payload_json, driver, provider_instance_id) VALUES
  ('pt-child-codex-1', 'child-app-codex', 'claudeAgent', 'idle', 1, '2026-06-01T00:05:20.000Z', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"child-claude-old","strength":"strong"}}', 'claudeAgent', 'claudeAgent'),
  ('pt-child-codex-2', 'child-app-codex', 'codex', 'idle', 2, '2026-06-01T00:05:50.000Z', '{"nativeThreadRef":{"driver":"codex","nativeId":"child-codex-active","strength":"strong"}}', 'codex', 'codex'),
  ('pt-child-native-codex', 'child-native-codex', 'codex', 'idle', 1, '2026-06-01T00:07:30.000Z', '{"nativeThreadRef":{"driver":"codex","nativeId":"native-codex-sub-1","strength":"strong"}}', 'codex', 'codex'),
  ('pt-child-agy-del', 'child-app-deleted', 'antigravity', 'idle', 1, '2026-06-01T00:09:20.000Z', '{"nativeThreadRef":{"driver":"antigravity","nativeId":"agy-del-1","strength":"strong"}}', 'antigravity', 'antigravity'),
  ('pt-child-pi', 'child-custom-origin', 'pi', 'idle', 1, '2026-06-01T00:09:40.000Z', '{"nativeThreadRef":{"driver":"pi","nativeId":"/tmp/2026-06-01T00-09-30-000Z_pi-child-1.jsonl","strength":"strong"}}', 'pi', 'pi');

-- 6 subagent rows spanning pt-claude, pt-codex, and pt-agy:
--   1. app_owned completed (pt-claude -> child-app-codex, delivery=delivered)
--   2. provider_native completed (pt-claude -> child-native-claude, no provider_threads)
--   3. provider_native failed (pt-codex -> child-native-codex, has provider_threads)
--   4. app_owned running (pt-agy -> child-app-deleted, deleted_at set)
--   5. app_owned failed (pt-agy -> child-missing, missing from threads & provider_threads!)
--   6. future_custom completed (pt-agy -> child-custom-origin, exercises other_origin)
INSERT INTO orchestration_v2_projection_subagents VALUES
  ('sub-1-app-codex', 'thread-rich', 'run-claude-1', 'node-1', 'codex', 'pt-child-codex-2', 'child-app-codex', 'app_owned', 'completed', '2026-06-01T00:05:05.000Z', '2026-06-01T00:05:50.000Z', '2026-06-01T00:05:55.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-2-native-claude', 'thread-rich', 'run-claude-1', 'node-1', 'claudeAgent', NULL, 'child-native-claude', 'provider_native', 'completed', '2026-06-01T00:05:10.000Z', '2026-06-01T00:05:40.000Z', '2026-06-01T00:05:40.000Z', '{"nativeTaskRef":{"driver":"claudeAgent","nativeId":"agent-xyz"}}', 'claudeAgent', 'claudeAgent', NULL),
  ('sub-3-native-codex', 'thread-rich', 'run-codex-2', 'node-2', 'codex', 'pt-child-native-codex', 'child-native-codex', 'provider_native', 'failed', '2026-06-01T00:07:05.000Z', '2026-06-01T00:07:30.000Z', '2026-06-01T00:07:30.000Z', '{}', 'codex', 'codex', NULL),
  ('sub-4-app-deleted', 'thread-rich', 'run-agy-3', 'node-3', 'antigravity_11xx', 'pt-child-agy-del', 'child-app-deleted', 'app_owned', 'running', '2026-06-01T00:09:05.000Z', NULL, '2026-06-01T00:09:15.000Z', '{}', 'antigravity', 'antigravity_11xx', 'pending'),
  ('sub-5-app-missing', 'thread-rich', 'run-agy-3', 'node-3', 'agentDelegate', NULL, 'child-missing', 'app_owned', 'failed', '2026-06-01T00:09:20.000Z', '2026-06-01T00:09:25.000Z', '2026-06-01T00:09:25.000Z', '{}', 'acpRegistry', 'agentDelegate', 'acknowledged'),
  ('sub-6-other', 'thread-rich', 'run-agy-3', 'node-3', 'pi', 'pt-child-pi', 'child-custom-origin', 'future_custom', 'completed', '2026-06-01T00:09:30.000Z', '2026-06-01T00:09:40.000Z', '2026-06-01T00:09:40.000Z', '{}', 'pi', 'pi', NULL);
"#);
    sql
}

#[test]
fn exchange_delegates_across_provider_spans_resolution_summary_and_wire_compat() {
    let Some(f) = Fixture::new(&delegates_fixture_sql()) else {
        return;
    };

    // 1. Wire compatibility: WITHOUT --delegates, delegates_summary and delegates are omitted.
    let plain = f.ok_json(&["exchange", "thread-rich", "--json"]);
    assert_eq!(plain["schema"], "tapes-exchange/1");
    assert!(plain.get("delegates_summary").is_none());
    assert!(plain.get("delegates").is_none());

    // 2. WITH --delegates: summary + all 6 rows across pt-claude, pt-codex, pt-agy.
    let v = f.ok_json(&["exchange", "thread-rich", "--delegates", "--json"]);
    assert_eq!(v["schema"], "tapes-exchange/1");
    assert_eq!(v["basis"], "t3-projection");

    let summary = &v["delegates_summary"];
    assert_eq!(summary["total"], 6);
    assert_eq!(summary["app_owned"], 3);
    assert_eq!(summary["provider_native"], 2);
    assert_eq!(summary["other_origin"], 1);
    assert_eq!(summary["by_status"]["completed"], 3);
    assert_eq!(summary["by_status"]["failed"], 2);
    assert_eq!(summary["by_status"]["running"], 1);
    assert_eq!(
        summary["drill_down_command"],
        format!("tapes exchange --delegates t3-thread://v2/{ENV}/thread-rich")
    );

    let delegates = v["delegates"].as_array().unwrap();
    assert_eq!(delegates.len(), 6);

    // Ordering: active-first (running), then terminal statuses newest-first.
    let order: Vec<&str> = delegates
        .iter()
        .map(|d| d["subagent_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        vec![
            "sub-4-app-deleted",
            "sub-6-other",
            "sub-5-app-missing",
            "sub-3-native-codex",
            "sub-2-native-claude",
            "sub-1-app-codex",
        ]
    );

    // Row 0: app_owned running deleted child on pt-agy -> surfaces FIRST even though older than sub-5/sub-6.
    let d0 = &delegates[0];
    assert_eq!(d0["subagent_id"], "sub-4-app-deleted");
    assert_eq!(d0["origin"], "app_owned");
    assert_eq!(d0["native_lineage"], false);
    assert_eq!(d0["status"], "running");
    assert!(d0.get("completed_at").is_none());
    assert_eq!(d0["parent_provider_thread_id"], "pt-agy");
    assert_eq!(d0["child_deleted"], true);
    assert_eq!(d0["child_title"], "Deleted Antigravity Worker");
    assert_eq!(d0["child_native_sessions"][0]["harness"], "antigravity");
    assert_eq!(d0["child_native_sessions"][0]["native_id"], "agy-del-1");

    // Row 1: newest terminal row, custom origin -> native_lineage=false, Pi native_id normalized from filename.
    let d1 = &delegates[1];
    assert_eq!(d1["subagent_id"], "sub-6-other");
    assert_eq!(d1["origin"], "future_custom");
    assert_eq!(d1["native_lineage"], false);
    assert_eq!(d1["child_native_sessions"][0]["harness"], "pi");
    assert_eq!(d1["child_native_sessions"][0]["native_id"], "pi-child-1");

    // Row 2: missing/pruned child row -> graceful fallback with child_link/child_title/child_native_sessions absent.
    let d2 = &delegates[2];
    assert_eq!(d2["subagent_id"], "sub-5-app-missing");
    assert_eq!(d2["child_thread_id"], "child-missing");
    assert_eq!(d2["origin"], "app_owned");
    assert_eq!(d2["native_lineage"], false);
    assert_eq!(d2["driver"], "acpRegistry");
    assert_eq!(d2["provider_instance_id"], "agentDelegate");
    assert_eq!(d2["completion_delivery_state"], "acknowledged");
    assert_eq!(d2["parent_provider_thread_id"], "pt-agy");
    assert!(d2.get("child_link").is_none());
    assert!(d2.get("child_title").is_none());
    assert!(d2.get("child_deleted").is_none());
    assert!(d2.get("child_native_sessions").is_none());

    // Row 3: provider_native Codex child on pt-codex -> native_lineage=true + child_native_sessions.
    let d3 = &delegates[3];
    assert_eq!(d3["subagent_id"], "sub-3-native-codex");
    assert_eq!(d3["origin"], "provider_native");
    assert_eq!(d3["native_lineage"], true);
    assert_eq!(d3["status"], "failed");
    assert_eq!(d3["parent_provider_thread_id"], "pt-codex");
    assert_eq!(d3["child_native_sessions"][0]["harness"], "codex");
    assert_eq!(
        d3["child_native_sessions"][0]["native_id"],
        "native-codex-sub-1"
    );

    // Row 4: provider_native Claude child -> native_lineage=true, no standalone provider_threads.
    let d4 = &delegates[4];
    assert_eq!(d4["subagent_id"], "sub-2-native-claude");
    assert_eq!(d4["origin"], "provider_native");
    assert_eq!(d4["native_lineage"], true);
    assert_eq!(d4["parent_provider_thread_id"], "pt-claude");
    assert!(d4.get("completion_delivery_state").is_none());
    assert_eq!(
        d4["child_link"],
        format!("t3-thread://v2/{ENV}/child-native-claude")
    );
    assert_eq!(d4["child_title"], "Claude Native Subagent");
    assert!(d4.get("child_native_sessions").is_none());

    // Row 5: oldest completed app_owned on pt-claude -> child-app-codex (multi-provider child, active first).
    let d5 = &delegates[5];
    assert_eq!(d5["subagent_id"], "sub-1-app-codex");
    assert_eq!(d5["origin"], "app_owned");
    assert_eq!(d5["native_lineage"], false);
    assert_eq!(d5["driver"], "codex");
    assert_eq!(d5["provider_instance_id"], "codex");
    assert_eq!(d5["status"], "completed");
    assert_eq!(d5["started_at"], "2026-06-01T00:05:05.000Z");
    assert_eq!(d5["completed_at"], "2026-06-01T00:05:50.000Z");
    assert_eq!(d5["updated_at"], "2026-06-01T00:05:55.000Z");
    assert_eq!(d5["completion_delivery_state"], "delivered");
    assert_eq!(d5["parent_provider_thread_id"], "pt-claude");
    assert_eq!(d5["child_provider_thread_id"], "pt-child-codex-2");
    assert_eq!(
        d5["child_link"],
        format!("t3-thread://v2/{ENV}/child-app-codex")
    );
    assert_eq!(d5["child_title"], "App-owned Codex Worker");
    assert!(d5.get("child_deleted").is_none());
    let d5_sessions = d5["child_native_sessions"].as_array().unwrap();
    assert_eq!(d5_sessions.len(), 2);
    assert_eq!(d5_sessions[0]["active"], true);
    assert_eq!(d5_sessions[0]["harness"], "codex");
    assert_eq!(d5_sessions[0]["native_id"], "child-codex-active");
    assert_eq!(d5_sessions[1]["active"], false);
    assert_eq!(d5_sessions[1]["harness"], "claude");
    assert_eq!(d5_sessions[1]["native_id"], "child-claude-old");

    // Verify child resolution agrees with T3Store::resolve on resolved child.
    let store = f.t3_store();
    let resolved = store.resolve("child-app-codex").unwrap();
    match resolved {
        agent_tapes_core::t3::Resolution::Native(native) => {
            assert_eq!(native.title, "App-owned Codex Worker");
            assert_eq!(native.harness, "codex");
            assert_eq!(native.native_id, "child-codex-active");
        }
        other => panic!("expected Resolution::Native, got {other:?}"),
    }

    // 3. Nested child safety: querying child-app-codex MUST return 0 delegates
    //    (must NOT self-match via subagents.provider_thread_id == pt-child-codex-2!).
    let child_delegates =
        agent_tapes_core::t3_exchange::read_thread_delegates(&store, "child-app-codex").unwrap();
    assert_eq!(child_delegates.summary.total, 0);
    assert!(child_delegates.delegates.is_empty());

    // 4. Direct lightweight library APIs (summarize_thread_delegates & read_thread_delegates) for O10.
    let direct_summary =
        agent_tapes_core::t3_exchange::summarize_thread_delegates(&store, "thread-rich").unwrap();
    assert_eq!(direct_summary.total, 6);
    assert_eq!(direct_summary.app_owned, 3);
    assert_eq!(direct_summary.provider_native, 2);
    assert_eq!(direct_summary.other_origin, 1);
    assert_eq!(direct_summary.by_status.get("completed"), Some(&3));
    assert_eq!(direct_summary.by_status.get("failed"), Some(&2));
    assert_eq!(direct_summary.by_status.get("running"), Some(&1));
    assert_eq!(
        direct_summary.drill_down_command,
        format!("tapes exchange --delegates t3-thread://v2/{ENV}/thread-rich")
    );

    let direct_full =
        agent_tapes_core::t3_exchange::read_thread_delegates(&store, "thread-rich").unwrap();
    assert_eq!(direct_full.basis, "t3-projection");
    assert_eq!(direct_full.summary, direct_summary);
    assert_eq!(direct_full.delegates.len(), 6);
    assert_eq!(
        direct_full
            .delegates
            .iter()
            .filter(|d| d.native_lineage)
            .count(),
        2
    );

    // 5. Human output renders caveat, summary, origin/native_lineage markers, deleted/unresolved states.
    let human = f.ok_text(&["exchange", "thread-rich", "--delegates"]);
    assert!(
        human.contains(
            "Host delegates (basis: t3-projection, mutable host state, not native stop-evidence):"
        ),
        "{human}"
    );
    assert!(
        human.contains("summary: total=6 (app_owned=3, provider_native=2, other=1) | status: completed=3, failed=2, running=1"),
        "{human}"
    );
    assert!(
        human.contains("provider_native [native_lineage]"),
        "{human}"
    );
    assert!(human.contains("child-missing [unresolved]"), "{human}");
    assert!(human.contains("[deleted]"), "{human}");
    assert!(human.contains("acpRegistry(agentDelegate)"), "{human}");
    assert!(
        human.contains("[native=codex:child-codex-active +1]"),
        "{human}"
    );
    let running_pos = human.find("  running  ").unwrap();
    let custom_pos = human.find("child-custom-origin").unwrap();
    let oldest_pos = human.find("child-app-codex").unwrap();
    assert!(
        running_pos < custom_pos && custom_pos < oldest_pos,
        "expected running delegate at top, then newest-first terminal delegates:\n{human}"
    );

    // 6. Tight --max-bytes retains active (running) delegates first while preserving full delegates_summary counts.
    let tight_out = f.run(&[
        "exchange",
        "thread-rich",
        "--delegates",
        "--prompts",
        "1",
        "--max-bytes",
        "4800",
        "--json",
    ]);
    assert!(
        tight_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tight_out.stderr)
    );
    assert!(
        tight_out.stdout.len() <= 4800 + 1,
        "tight JSON output {} exceeded 4800 bytes",
        tight_out.stdout.len()
    );
    let tight: Value = serde_json::from_slice(&tight_out.stdout).unwrap();
    assert_eq!(tight["delegates_summary"]["total"], 6);
    assert_eq!(tight["delegates_summary"]["app_owned"], 3);
    assert_eq!(tight["delegates_summary"]["provider_native"], 2);
    let tight_delegates = tight["delegates"].as_array().unwrap();
    let kept = tight_delegates.len();
    assert!(
        kept > 0 && kept < 6,
        "expected tight --max-bytes to drop lower-priority delegates while keeping active ones, kept {kept}"
    );
    assert_eq!(tight_delegates[0]["subagent_id"], "sub-4-app-deleted");
    assert_eq!(tight_delegates[0]["status"], "running");
    assert_eq!(
        tight["truncation"]["delegates_omitted_by_byte_budget"],
        6 - kept
    );
    assert_eq!(tight["truncation"]["max_bytes_capped"], true);
    assert_eq!(tight["truncated"], true);
}

#[test]
fn exchange_delegates_prioritize_old_active_under_tight_budget_and_support_status_filter() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };
    f.exec_sql(r#"
INSERT INTO orchestration_v2_projection_runs VALUES
  ('run-agy-1', 'thread-rich', 1, 'antigravity', 'pt-agy', 'running', '2026-06-01T00:01:00.000Z', NULL, '{}', 'antigravity');

INSERT INTO orchestration_v2_projection_threads VALUES
  ('child-run-old', 'proj-1', 'Oldest Running Worker', 'codex', 'full-access', 'default', NULL, '2026-06-01T00:01:00.000Z', '2026-06-01T00:01:00.000Z', NULL, NULL, '{}'),
  ('child-run-new', 'proj-1', 'Newer Running Worker', 'codex', 'full-access', 'default', NULL, '2026-06-01T00:02:00.000Z', '2026-06-01T00:02:00.000Z', NULL, NULL, '{}'),
  ('child-queued', 'proj-1', 'Queued Worker', 'codex', 'full-access', 'default', NULL, '2026-06-01T00:01:30.000Z', '2026-06-01T00:01:30.000Z', NULL, NULL, '{}'),
  ('child-pending', 'proj-1', 'Pending Worker', 'codex', 'full-access', 'default', NULL, '2026-06-01T00:01:45.000Z', '2026-06-01T00:01:45.000Z', NULL, NULL, '{}');

INSERT INTO orchestration_v2_projection_subagents VALUES
  ('sub-run-old', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-run-old', 'app_owned', 'running', '2026-06-01T00:01:00.000Z', NULL, '2026-06-01T00:01:05.000Z', '{}', 'codex', 'codex', NULL),
  ('sub-queued', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-queued', 'app_owned', 'queued', '2026-06-01T00:01:30.000Z', NULL, '2026-06-01T00:01:30.000Z', '{}', 'codex', 'codex', NULL),
  ('sub-pending', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-pending', 'app_owned', 'pending', '2026-06-01T00:01:45.000Z', NULL, '2026-06-01T00:01:45.000Z', '{}', 'codex', 'codex', NULL),
  ('sub-run-new', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-run-new', 'app_owned', 'running', '2026-06-01T00:02:00.000Z', NULL, '2026-06-01T00:02:05.000Z', '{}', 'codex', 'codex', NULL),
  ('sub-done-01', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-01', 'app_owned', 'completed', '2026-06-01T00:10:01.000Z', '2026-06-01T00:10:02.000Z', '2026-06-01T00:10:02.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-done-02', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-02', 'app_owned', 'completed', '2026-06-01T00:10:03.000Z', '2026-06-01T00:10:04.000Z', '2026-06-01T00:10:04.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-done-03', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-03', 'app_owned', 'failed', '2026-06-01T00:10:05.000Z', '2026-06-01T00:10:06.000Z', '2026-06-01T00:10:06.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-done-04', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-04', 'app_owned', 'idle', '2026-06-01T00:10:07.000Z', '2026-06-01T00:10:08.000Z', '2026-06-01T00:10:08.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-done-05', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-05', 'app_owned', 'completed', '2026-06-01T00:10:09.000Z', '2026-06-01T00:10:10.000Z', '2026-06-01T00:10:10.000Z', '{}', 'codex', 'codex', 'delivered'),
  ('sub-done-06', 'thread-rich', 'run-agy-1', 'n1', 'codex', NULL, 'child-done-06', 'app_owned', 'completed', '2026-06-01T00:10:11.000Z', '2026-06-01T00:10:12.000Z', '2026-06-01T00:10:12.000Z', '{}', 'codex', 'codex', 'delivered');
"#);

    // 1. Full JSON ordering: running (newest-first), then queued/pending (newest-first), then terminal (newest-first).
    let full = f.ok_json(&[
        "exchange",
        "thread-rich",
        "--delegates",
        "--prompts",
        "0",
        "--json",
    ]);
    let ids: Vec<&str> = full["delegates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["subagent_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "sub-run-new",
            "sub-run-old",
            "sub-pending",
            "sub-queued",
            "sub-done-06",
            "sub-done-05",
            "sub-done-04",
            "sub-done-03",
            "sub-done-02",
            "sub-done-01",
        ]
    );

    // 2. Tight --max-bytes keeps the old running delegates ahead of all 6 newer completed/failed/idle rows.
    let tight = f.ok_json(&[
        "exchange",
        "thread-rich",
        "--delegates",
        "--prompts",
        "0",
        "--max-bytes",
        "4400",
        "--json",
    ]);
    let tight_ids: Vec<&str> = tight["delegates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["subagent_id"].as_str().unwrap())
        .collect();
    assert!(
        tight_ids.len() >= 2 && tight_ids.len() < 10,
        "expected tight budget to keep a strict prefix including running delegates, got {tight_ids:?}"
    );
    assert_eq!(tight_ids[0], "sub-run-new");
    assert_eq!(tight_ids[1], "sub-run-old");
    assert_eq!(
        tight["truncation"]["delegates_omitted_by_byte_budget"],
        10 - tight_ids.len()
    );

    // Human output under tight budget shows active-first note and places running rows at the top.
    let tight_human = f.ok_text(&[
        "exchange",
        "thread-rich",
        "--delegates",
        "--prompts",
        "0",
        "--max-bytes",
        "4400",
    ]);
    assert!(
        tight_human.contains("(active first, newest first):"),
        "{tight_human}"
    );
    let pos_run_new = tight_human.find("Newer Running Worker").unwrap();
    let pos_run_old = tight_human.find("Oldest Running Worker").unwrap();
    assert!(
        pos_run_new < pos_run_old,
        "expected newer running delegate before older running delegate:\n{tight_human}"
    );

    // 3. --delegate-status running implies --delegates, returns only running rows, preserves full summary,
    //    and does not falsely report delegates_omitted_by_byte_budget.
    let only_running = f.ok_json(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "0",
        "--delegate-status",
        "running",
        "--json",
    ]);
    assert_eq!(only_running["window"]["delegate_status"], "running");
    assert_eq!(only_running["delegates_summary"]["total"], 10);
    assert_eq!(only_running["delegates_summary"]["by_status"]["running"], 2);
    assert_eq!(
        only_running["delegates_summary"]["by_status"]["completed"],
        4
    );
    let run_ids: Vec<&str> = only_running["delegates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["subagent_id"].as_str().unwrap())
        .collect();
    assert_eq!(run_ids, vec!["sub-run-new", "sub-run-old"]);
    assert!(only_running["truncation"]
        .get("delegates_omitted_by_byte_budget")
        .is_none());

    let running_human = f.ok_text(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "0",
        "--delegate-status",
        "running",
    ]);
    assert!(
        running_human.contains("filter: status=running (2 matching of 10 total, newest first):"),
        "{running_human}"
    );
    assert!(
        running_human.contains("Newer Running Worker"),
        "{running_human}"
    );
    assert!(
        running_human.contains("Oldest Running Worker"),
        "{running_human}"
    );
    assert!(!running_human.contains("child-done-06"), "{running_human}");

    // 4. --delegate-status with zero matching rows keeps thread-wide summary and reports empty filter cleanly.
    let none = f.ok_json(&[
        "exchange",
        "thread-rich",
        "--delegates",
        "--prompts",
        "0",
        "--delegate-status",
        "cancelled",
        "--json",
    ]);
    assert_eq!(none["window"]["delegate_status"], "cancelled");
    assert_eq!(none["delegates_summary"]["total"], 10);
    assert!(none["delegates"].as_array().unwrap().is_empty());
    let none_human = f.ok_text(&[
        "exchange",
        "thread-rich",
        "--prompts",
        "0",
        "--delegate-status",
        "cancelled",
    ]);
    assert!(
        none_human.contains("(no host delegates with status `cancelled` recorded for this thread)"),
        "{none_human}"
    );

    // 5. Empty --delegate-status is refused with exit code 2 (misuse).
    let bad = f.run(&["exchange", "thread-rich", "--delegate-status", "   "]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("--delegate-status cannot be empty"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn exchange_delegates_refuses_missing_subagents_table_and_columns_by_name() {
    // 1. Missing orchestration_v2_projection_subagents table:
    //    plain `tapes exchange` succeeds, `--delegates` and direct API refuse by exact table name.
    let no_subagents_sql = r#"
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
CREATE TABLE orchestration_v2_projection_turn_items (
  turn_item_id TEXT PRIMARY KEY, thread_id TEXT, provider_thread_id TEXT,
  provider_turn_id TEXT, ordinal INTEGER, type TEXT, payload_json TEXT
);
INSERT INTO orchestration_v2_projection_threads VALUES
  ('t1', 'Older DB Thread', 'codex', NULL, NULL, '{}');
"#;
    if let Some(f) = Fixture::new(no_subagents_sql) {
        let plain = f.ok_json(&["exchange", "t1", "--json"]);
        assert_eq!(plain["thread"]["thread_id"], "t1");

        let err = f.err_text(&["exchange", "t1", "--delegates"]);
        assert!(
            err.contains("missing required table orchestration_v2_projection_subagents"),
            "{err}"
        );

        let store = f.t3_store();
        let api_err = agent_tapes_core::t3_exchange::summarize_thread_delegates(&store, "t1")
            .unwrap_err()
            .to_string();
        assert!(
            api_err.contains("missing required table orchestration_v2_projection_subagents"),
            "{api_err}"
        );
    }

    // 2. Missing required columns (e.g. completion_delivery_state, provider_instance_id) on subagents:
    let old_subagents_sql = r#"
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
CREATE TABLE orchestration_v2_projection_turn_items (
  turn_item_id TEXT PRIMARY KEY, thread_id TEXT, provider_thread_id TEXT,
  provider_turn_id TEXT, ordinal INTEGER, type TEXT, payload_json TEXT
);
CREATE TABLE orchestration_v2_projection_subagents (
  subagent_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  provider_thread_id TEXT,
  child_thread_id TEXT,
  origin TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at TEXT,
  completed_at TEXT,
  updated_at TEXT NOT NULL,
  driver TEXT
);
INSERT INTO orchestration_v2_projection_threads VALUES
  ('t1', 'Older Subagents DB', 'codex', NULL, NULL, '{}');
"#;
    if let Some(f) = Fixture::new(old_subagents_sql) {
        let err = f.err_text(&["exchange", "t1", "--delegates"]);
        assert!(
            err.contains("orchestration_v2_projection_subagents")
                && err.contains("provider_instance_id")
                && err.contains("completion_delivery_state"),
            "{err}"
        );
    }
}

#[test]
fn lineage_json_is_byte_identical_with_or_without_t3_subagents_rows() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };
    f.install_origin_fixtures();

    let t3_link = format!("t3-thread://v2/{ENV}/thread-codex-origin");

    // Baseline: 0 rows in orchestration_v2_projection_subagents.
    let before_native = f.run(&["lineage", CODEX_ID, "--json"]);
    assert!(
        before_native.status.success(),
        "{}",
        String::from_utf8_lossy(&before_native.stderr)
    );
    let before_link = f.run(&["lineage", &t3_link, "--json"]);
    assert!(
        before_link.status.success(),
        "{}",
        String::from_utf8_lossy(&before_link.stderr)
    );
    let before_json: Value = serde_json::from_slice(&before_native.stdout).unwrap();
    assert_eq!(before_json["schema"], "tapes-lineage/5");

    // Populate orchestration_v2_projection_subagents with BOTH app_owned and provider_native rows
    // (plus child threads and child provider threads) for thread-codex-origin.
    f.exec_sql(r#"
INSERT INTO orchestration_v2_projection_runs VALUES
  ('run-codex-orig-1', 'thread-codex-origin', 1, 'codex', 'pt-codex-orig', 'completed', '2026-06-01T00:10:00.000Z', '2026-06-01T00:20:00.000Z', '{}', 'codex');
INSERT INTO orchestration_v2_projection_threads VALUES
  ('child-neg-app', 'proj-1', 'App Delegate Child', 'claudeAgent', 'full-access', 'default', 'pt-neg-app', '2026-06-01T00:11:00.000Z', '2026-06-01T00:12:00.000Z', NULL, NULL, '{}'),
  ('child-neg-native', 'proj-1', 'Native Subagent Child', 'codex', 'full-access', 'default', 'pt-neg-native', '2026-06-01T00:13:00.000Z', '2026-06-01T00:14:00.000Z', NULL, NULL, '{}');
INSERT INTO orchestration_v2_projection_provider_threads
  (provider_thread_id, thread_id, provider, status, last_run_ordinal, updated_at, payload_json, driver, provider_instance_id) VALUES
  ('pt-neg-app', 'child-neg-app', 'claudeAgent', 'idle', 1, '2026-06-01T00:12:00.000Z', '{"nativeThreadRef":{"driver":"claudeAgent","nativeId":"neg-claude-1","strength":"strong"}}', 'claudeAgent', 'claudeAgent'),
  ('pt-neg-native', 'child-neg-native', 'codex', 'idle', 1, '2026-06-01T00:14:00.000Z', '{"nativeThreadRef":{"driver":"codex","nativeId":"neg-codex-1","strength":"strong"}}', 'codex', 'codex');
INSERT INTO orchestration_v2_projection_subagents VALUES
  ('sub-neg-app', 'thread-codex-origin', 'run-codex-orig-1', 'node-1', 'claudeAgent', 'pt-neg-app', 'child-neg-app', 'app_owned', 'completed', '2026-06-01T00:11:00.000Z', '2026-06-01T00:12:00.000Z', '2026-06-01T00:12:00.000Z', '{}', 'claudeAgent', 'claudeAgent', 'delivered'),
  ('sub-neg-native', 'thread-codex-origin', 'run-codex-orig-1', 'node-1', 'codex', 'pt-neg-native', 'child-neg-native', 'provider_native', 'completed', '2026-06-01T00:13:00.000Z', '2026-06-01T00:14:00.000Z', '2026-06-01T00:14:00.000Z', '{}', 'codex', 'codex', NULL);
"#);

    // Positive check: tapes exchange --delegates DOES see the 2 host-projected rows.
    let ex = f.ok_json(&["exchange", &t3_link, "--delegates", "--json"]);
    assert_eq!(ex["delegates_summary"]["total"], 2);
    assert_eq!(ex["delegates_summary"]["app_owned"], 1);
    assert_eq!(ex["delegates_summary"]["provider_native"], 1);

    // Negative control: tapes lineage --json (tapes-lineage/5) MUST be 100% byte-identical!
    let after_native = f.run(&["lineage", CODEX_ID, "--json"]);
    assert!(
        after_native.status.success(),
        "{}",
        String::from_utf8_lossy(&after_native.stderr)
    );
    let after_link = f.run(&["lineage", &t3_link, "--json"]);
    assert!(
        after_link.status.success(),
        "{}",
        String::from_utf8_lossy(&after_link.stderr)
    );
    assert_eq!(
        before_native.stdout, after_native.stdout,
        "tapes lineage <native-id> --json changed when T3 subagent rows were inserted!"
    );
    assert_eq!(
        before_link.stdout, after_link.stdout,
        "tapes lineage <t3-link> --json changed when T3 subagent rows were inserted!"
    );
}

#[test]
fn exchange_separates_later_activity_from_a_direct_reply() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };
    f.exec_sql(r#"
INSERT INTO orchestration_v2_projection_messages VALUES
 ('n-wake','thread-rich','r9','n9','user',0,'2026-06-01T00:09:20.000Z','2026-06-01T00:09:20.000Z','{"createdBy":"agent","creationSource":"server","notification":{}}'),
 ('o-finish','thread-rich','r10','n10','assistant',0,'2026-06-01T00:09:20.000Z','2026-06-01T00:09:20.000Z','{"createdBy":"agent","creationSource":"provider","text":"Deployed 🚀"}'),
 ('p-scheduled','thread-rich','r10','n10','user',0,'2026-06-01T00:10:31.000Z','2026-06-01T00:10:31.000Z','{"createdBy":"user","creationSource":"server","scheduledTaskId":"task"}');
"#);
    let args = [
        "exchange",
        "thread-rich",
        "--from",
        "m-op-09",
        "--to",
        "m-op-09",
        "--json",
    ];
    let v = f.ok_json(&args);
    let pair = &v["exchanges"][0];
    assert_eq!(pair["assistant"]["message_id"], "m-as-09b");
    assert_eq!(pair["later_assistant"]["message_id"], "o-finish");
    assert_eq!(pair["intervening_by_origin"]["agent/server"], 1);
    let capped = f.ok_json(&["exchange", "thread-rich", "--turn-chars", "3", "--json"]);
    let pairs = &capped["exchanges"];
    assert!(pairs[0].get("assistant").is_none());
    assert_eq!(
        pairs[0]["later_assistant"]["message_id"],
        "m-as-after-intervening"
    );
    assert_eq!(pairs[1]["later_assistant"]["text"], "Dep");
    assert_eq!(pairs[1]["later_assistant"]["text_chars"], 10);
    assert_eq!(capped["truncation"]["turn_chars_truncated"], 7);
    assert_eq!(pairs[2]["intervening_by_origin"]["user/server"], 1);
    assert!(pairs[2].get("later_assistant").is_none());
    let human = f.ok_text(&["exchange", "thread-rich"]);
    assert!(human.contains("Later thread activity") && human.contains("Deployed 🚀"));
}

#[test]
fn exchange_reports_optional_provider_handoff_without_replaying_it() {
    let Some(f) = Fixture::new(&rich_thread_sql()) else {
        return;
    };
    let read = || f.ok_json(&["exchange", "thread-rich", "--json"]);
    let plain = read();
    assert!(plain.get("provider_handoff").is_none());
    f.exec_sql(r#"
CREATE TABLE orchestration_v2_projection_context_handoffs (
 context_handoff_id TEXT PRIMARY KEY, thread_id TEXT, target_run_id TEXT,
 to_provider_thread_id TEXT, strategy TEXT, status TEXT, updated_at TEXT, payload_json TEXT
);
INSERT INTO orchestration_v2_projection_runs (run_id,thread_id,ordinal,provider,provider_thread_id,status,requested_at,payload_json)
 VALUES ('r8','thread-rich',8,'antigravity','pt-agy','completed','2026-06-01T00:08:00Z','{}');
INSERT INTO orchestration_v2_projection_context_handoffs VALUES
 ('h','thread-rich','r8','pt-agy','delta_since_target_last_seen','ready','2026-06-01T00:08:00Z',
 '{"coveredRunOrdinals":{"from":6,"to":7},"history":{"messages":[{"itemId":"ti-op-07","text":"PRIVATE"}],"omittedItems":3,"omittedItemIds":["ti-op-06"]},"summaryText":"PRIVATE"}');
INSERT INTO orchestration_v2_projection_turn_items VALUES
 ('hand','thread-rich','r8','n8','pt-agy',NULL,NULL,29,'handoff','completed','2026-06-01T00:08:00Z',
 '{"contextHandoffId":"h","fromModelSelections":[{"model":"source"}],"toModel":"destination","summary":"PRIVATE"}');
"#);
    let got = read();
    let h = &got["provider_handoff"];
    assert_eq!(h["target_run"], 8, "{h}");
    assert_eq!(h["selected_items"], 1);
    assert_eq!(h["omitted_items"], 3);
    assert_eq!(h["prompt_coverage"]["m-op-06"], "omitted");
    assert_eq!(h["prompt_coverage"]["m-op-07"], "selected");
    assert!(h["prompt_coverage"].get("m-op-08").is_none());
    assert_eq!(got["exchanges"], plain["exchanges"]);
    assert!(!got.to_string().contains("PRIVATE"));
    let human = f.ok_text(&["exchange", "thread-rich"]);
    assert!(
        human.contains("source → destination")
            && human.contains("handoff=omitted")
            && !human.contains("PRIVATE"),
        "{human}"
    );
    let tight = f.ok_json(&["exchange", "thread-rich", "--max-bytes", "2048", "--json"]);
    assert!(tight.get("provider_handoff").is_none());
    assert_eq!(tight["truncation"]["handoff_omitted_by_byte_budget"], true);
    f.exec_sql(
        r#"UPDATE orchestration_v2_projection_context_handoffs
        SET strategy='full_thread_summary',
        payload_json=json_set(payload_json,'$.history.omittedItemIds[1]','ti-op-07')"#,
    );
    let ambiguous = read();
    assert_eq!(
        ambiguous["provider_handoff"]["strategy"],
        "full_thread_summary"
    );
    assert!(ambiguous["provider_handoff"]["prompt_coverage"]
        .get("m-op-07")
        .is_none());
    f.exec_sql("INSERT INTO orchestration_v2_projection_context_handoffs SELECT 'other',thread_id,target_run_id,to_provider_thread_id,strategy,status,updated_at,payload_json FROM orchestration_v2_projection_context_handoffs");
    assert!(read().get("provider_handoff").is_none());
    f.exec_sql(
        "DELETE FROM orchestration_v2_projection_context_handoffs WHERE context_handoff_id='other'",
    );
    f.exec_sql(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='pt-claude'",
    );
    assert!(read().get("provider_handoff").is_none());
    f.exec_sql("UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='pt-agy'; UPDATE orchestration_v2_projection_context_handoffs SET payload_json='invalid';");
    let broken = read();
    assert!(broken.get("provider_handoff").is_none());
    assert_eq!(broken["exchanges"], plain["exchanges"]);
}
