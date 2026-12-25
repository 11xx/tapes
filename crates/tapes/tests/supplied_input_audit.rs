use std::collections::BTreeMap;
use std::fs;
#[cfg(feature = "zip")]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

static TEMP_ROOTS: AtomicU64 = AtomicU64::new(0);

fn tapes() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tapes"));
    command.env_remove("T3CODE_HOME");
    command.env("TAPES_OFFLINE", "1");
    command.env_remove("PI_SESSION_FILE");
    command
}

fn run(arguments: &[String]) -> Output {
    tapes().args(arguments).output().unwrap()
}

fn successful_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn conversation(id: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "id": id,
        "title": id,
        "current_node": "message",
        "mapping": {
            "message": {
                "parent": null,
                "message": {
                    "id": format!("{id}-message"),
                    "author": {"role": "assistant"},
                    "content": {"parts": [text]}
                }
            }
        }
    }]))
    .unwrap()
}

#[test]
fn another_input_gap_does_not_become_a_local_byte_range() {
    let root = TempRoot::new("qualified-collection-gaps");
    let valid = root.path().join("valid.json");
    let invalid = root.path().join("invalid.json");
    fs::write(&valid, conversation("known", "complete member")).unwrap();
    fs::write(&invalid, format!("{}!", " ".repeat(1_000))).unwrap();
    let mut listing = input_args("list", &valid);
    listing.extend(["--input".to_owned(), invalid.display().to_string()]);
    let listed = successful_json(run(&listing));
    let occurrence = listed["sessions"][0]["occurrence"].as_str().unwrap();
    let mut show = input_args("show", &valid);
    show.extend([
        "--input".to_owned(),
        invalid.display().to_string(),
        "--occurrence".to_owned(),
        occurrence.to_owned(),
    ]);
    let shown = successful_json(run(&show));
    assert_eq!(shown["truncated"], true);
    assert!(shown["read"]["gaps"].as_array().is_none_or(Vec::is_empty));
}

#[cfg(feature = "zip")]
fn report(backing: Option<&str>, identity: &str, body: &str) -> Vec<u8> {
    let mut value = json!({
        "widget_session_id": identity,
        "widget_state": {
            "status": "completed",
            "report_message": {
                "author": {"role": "assistant"},
                "content": {"parts": [body]}
            }
        }
    });
    if let Some(backing) = backing {
        value["backing_conversation_id"] = Value::String(backing.to_owned());
    }
    serde_json::to_vec(&value).unwrap()
}

fn manifest(
    conversation_files: &[&str],
    library_files: &[&str],
    logical_library_members: &[&str],
    sizes: &BTreeMap<&str, usize>,
) -> Vec<u8> {
    let mut logical_files = serde_json::Map::new();
    logical_files.insert(
        "conversations.json".to_owned(),
        json!({
            "files": conversation_files,
            "shard_count": conversation_files.len(),
            "sharded": conversation_files.len() > 1
        }),
    );
    if !library_files.is_empty() {
        logical_files.insert(
            "library_files.json".to_owned(),
            json!({"files": library_files, "sharded": false}),
        );
    }
    for member in logical_library_members {
        logical_files.insert(
            (*member).to_owned(),
            json!({"files": [member], "sharded": false}),
        );
    }
    let export_files = sizes
        .iter()
        .map(|(path, size)| json!({"path": path, "size_bytes": size}))
        .collect::<Vec<_>>();
    serde_json::to_vec(&json!({
        "version": 1,
        "logical_files": logical_files,
        "export_files": export_files
    }))
    .unwrap()
}

#[cfg(feature = "zip")]
fn archive(path: &Path, members: &[(&str, &[u8])]) {
    let file = fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    for (name, body) in members {
        writer.start_file(*name, options).unwrap();
        writer.write_all(body).unwrap();
    }
    writer.finish().unwrap();
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "tapes-supplied-audit-{name}-{}-{}",
            std::process::id(),
            TEMP_ROOTS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn input_args(command: &str, input: &Path) -> Vec<String> {
    vec![
        command.to_owned(),
        "--input".to_owned(),
        input.display().to_string(),
        "--json".to_owned(),
    ]
}

#[cfg(feature = "zip")]
#[test]
fn native_manifest_selects_conversation_and_associated_library_members() {
    let root = TempRoot::new("manifest");
    let conversation_bytes = conversation("included", "selected body");
    let unrelated = conversation("excluded", "unrelated body");
    let library =
        br#"[{"file_id":"report.dat","origination_message_id":"included-message"}]"#.to_vec();
    let report = report(None, "report-id", "associated body");
    fs::write(
        root.path().join("conversations-000.json"),
        &conversation_bytes,
    )
    .unwrap();
    fs::write(root.path().join("unrelated.json"), &unrelated).unwrap();
    fs::write(root.path().join("library_files.json"), &library).unwrap();
    fs::write(root.path().join("report.dat"), &report).unwrap();
    fs::write(
        root.path().join("account.json"),
        conversation("account-json", "must not be parsed"),
    )
    .unwrap();
    fs::create_dir_all(root.path().join("sites")).unwrap();
    fs::write(
        root.path().join("sites/export_manifest.json"),
        conversation("nested-manifest-json", "must not be parsed"),
    )
    .unwrap();

    let mut sizes = BTreeMap::new();
    sizes.insert("conversations-000.json", conversation_bytes.len());
    sizes.insert("library_files.json", library.len());
    sizes.insert("report.dat", report.len());
    fs::write(
        root.path().join("export_manifest.json"),
        manifest(
            &["conversations-000.json"],
            &["library_files.json"],
            &["report.dat"],
            &sizes,
        ),
    )
    .unwrap();

    let directory = successful_json(run(&input_args("list", root.path())));
    let sessions = directory["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], "included");
    assert!(directory["unsearched"].as_array().unwrap().is_empty());

    let mut show = input_args("show", root.path());
    show.splice(1..1, ["included".to_owned()]);
    let shown = successful_json(run(&show));
    assert_eq!(shown["artifacts"][0]["backing"], "included");
    assert_eq!(shown["artifacts"][0]["body"]["text"], "associated body");

    let zip_path = root.path().join("native-export.zip");
    let manifest_bytes = manifest(
        &["conversations-000.json"],
        &["library_files.json"],
        &["report.dat"],
        &sizes,
    );
    archive(
        &zip_path,
        &[
            ("export_manifest.json", &manifest_bytes),
            ("conversations-000.json", &conversation_bytes),
            ("unrelated.json", &unrelated),
            ("library_files.json", &library),
            ("report.dat", &report),
            ("user_settings.json", &unrelated),
            ("sites/export_manifest.json", &unrelated),
        ],
    );
    let zipped = successful_json(run(&input_args("list", &zip_path)));
    let sessions = zipped["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], "included");
    assert!(zipped["unsearched"].as_array().unwrap().is_empty());
}

/// The official export's library entries name a report by the member stem
/// (`file_<hex>` for `file_<hex>.dat`) and its originating conversation by
/// `origination_thread_id`, while the report's own widget state names a
/// backing session the export does not contain.
#[cfg(feature = "zip")]
#[test]
fn library_reports_join_their_originating_conversation_by_member_stem() {
    let root = TempRoot::new("library-stem");
    let conversation_bytes = conversation("originating", "voice conversation");
    let library = serde_json::to_vec(&json!([
        {"file_id": "file_00aa", "origination_thread_id": "originating"},
        {"file_id": "file_00bb", "origination_thread_id": "unreached"}
    ]))
    .unwrap();
    let joined = report(Some("backing-session-a"), "report-a", "joined body");
    let orphan = report(Some("backing-session-b"), "report-b", "orphan body");
    let mut sizes = BTreeMap::new();
    sizes.insert("conversations-000.json", conversation_bytes.len());
    sizes.insert("library_files.json", library.len());
    sizes.insert("file_00aa.dat", joined.len());
    sizes.insert("file_00bb.dat", orphan.len());
    let manifest_bytes = manifest(
        &["conversations-000.json"],
        &["library_files.json"],
        &["file_00aa.dat", "file_00bb.dat"],
        &sizes,
    );
    let zip_path = root.path().join("native-export.zip");
    archive(
        &zip_path,
        &[
            ("export_manifest.json", &manifest_bytes),
            ("conversations-000.json", &conversation_bytes),
            ("library_files.json", &library),
            ("file_00aa.dat", &joined),
            ("file_00bb.dat", &orphan),
        ],
    );

    let mut show = input_args("show", &zip_path);
    show.splice(1..1, ["originating".to_owned()]);
    let shown = successful_json(run(&show));
    let artifacts = shown["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0]["identity"], "report-a");
    assert_eq!(artifacts[0]["originating_conversation"], "originating");
    assert_eq!(artifacts[0]["backing"], "backing-session-a");
    let part = shown["turns"][0]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["native_kind"] == "openai-library-report")
        .expect("the report is a part of the originating conversation");
    assert_eq!(part["reference"]["body"]["text"], "joined body");

    let listed = successful_json(run(&input_args("list", &zip_path)));
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 2);
    let unsearched = listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(
        unsearched
            .iter()
            .any(|entry| entry.contains("file_00bb.dat")),
        "{unsearched:?}"
    );
    assert!(
        !unsearched
            .iter()
            .any(|entry| entry.contains("file_00aa.dat")),
        "{unsearched:?}"
    );
}

#[cfg(feature = "zip")]
fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `export --evidence` copies the conversation record's span and each
/// associated report member byte for byte beside the bundle, names each file
/// by its SHA-256, and says where every byte came from; a report no
/// conversation reached is not copied.
#[cfg(feature = "zip")]
#[test]
fn evidence_export_copies_the_record_and_its_reports_verbatim() {
    let root = TempRoot::new("evidence");
    let conversation_bytes = conversation("originating", "voice conversation");
    let library = serde_json::to_vec(&json!([
        {"file_id": "file_00aa", "origination_thread_id": "originating"},
        {"file_id": "file_00bb", "origination_thread_id": "unreached"}
    ]))
    .unwrap();
    let joined = report(Some("backing-session-a"), "report-a", "joined body");
    let orphan = report(Some("backing-session-b"), "report-b", "orphan body");
    let mut sizes = BTreeMap::new();
    sizes.insert("conversations-000.json", conversation_bytes.len());
    sizes.insert("library_files.json", library.len());
    sizes.insert("file_00aa.dat", joined.len());
    sizes.insert("file_00bb.dat", orphan.len());
    let manifest_bytes = manifest(
        &["conversations-000.json"],
        &["library_files.json"],
        &["file_00aa.dat", "file_00bb.dat"],
        &sizes,
    );
    let zip_path = root.path().join("native-export.zip");
    archive(
        &zip_path,
        &[
            ("export_manifest.json", &manifest_bytes),
            ("conversations-000.json", &conversation_bytes),
            ("library_files.json", &library),
            ("file_00aa.dat", &joined),
            ("file_00bb.dat", &orphan),
        ],
    );
    let bundle = root.path().join("bundle");
    let exported = run(&[
        "export".to_owned(),
        "originating".to_owned(),
        "--input".to_owned(),
        zip_path.display().to_string(),
        "--evidence".to_owned(),
        "--bundle".to_owned(),
        bundle.display().to_string(),
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let json_path = fs::read_dir(&bundle)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let projection: Value = serde_json::from_slice(&fs::read(&json_path).unwrap()).unwrap();
    let evidence = json_path.with_extension("evidence");
    assert!(
        String::from_utf8_lossy(&exported.stdout)
            .contains(&evidence.join("manifest.json").display().to_string()),
        "{}",
        String::from_utf8_lossy(&exported.stdout)
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(evidence.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["schema"], "tapes-evidence/2");
    assert_eq!(manifest["reader"]["package"], "agent-tapes-core");
    assert_eq!(manifest["associations_resolvable"], true);
    let zip_bytes = fs::read(&zip_path).unwrap();
    assert_eq!(manifest["input"]["bytes"], zip_bytes.len());
    assert_eq!(manifest["input"]["sha256"], sha256(&zip_bytes));
    assert_eq!(manifest["projection"]["schema"], projection["schema"]);

    let span = &projection["read"]["records"][0];
    let (start, end) = (
        span["start"].as_u64().unwrap() as usize,
        span["end"].as_u64().unwrap() as usize,
    );
    let record = &conversation_bytes[start..end];
    let files = manifest["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{manifest}");
    for (file, role, source, member) in [
        (&files[0], "record", record, "conversations-000.json"),
        (&files[1], "report", &joined[..], "file_00aa.dat"),
    ] {
        assert_eq!(file["role"], role, "{file}");
        assert_eq!(file["sha256"], sha256(source), "{file}");
        assert_eq!(file["bytes"], source.len(), "{file}");
        assert_eq!(file["member"]["name"], member, "{file}");
        let copied = fs::read(evidence.join(file["file"].as_str().unwrap())).unwrap();
        assert_eq!(copied, source, "{role} bytes are copied verbatim");
    }
    assert_eq!(files[0]["span"], *span);
    assert_eq!(files[1]["member"]["size"], joined.len());
    assert_eq!(projection["read"]["record_sha256"][0], files[0]["sha256"]);
    assert_eq!(
        manifest["associations"],
        json!([{"member": "file_00aa.dat", "named_by": ["originating_conversation"], "copied": true}])
    );
    assert_eq!(manifest["gaps"], json!([]));
    assert!(!fs::read_dir(&evidence).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .contains("partial")));

    let installed = run(&[
        "export".to_owned(),
        "some-session".to_owned(),
        "--evidence".to_owned(),
    ]);
    assert!(!installed.status.success());
    assert!(String::from_utf8_lossy(&installed.stderr).contains("supplied input"));
}

#[cfg(feature = "zip")]
#[test]
fn evidence_reuses_identical_report_bytes_without_false_gaps() {
    let root = TempRoot::new("duplicate-evidence");
    let conversation_bytes = conversation("originating", "voice conversation");
    let library = serde_json::to_vec(&json!([
        {"file_id": "file_00aa", "origination_thread_id": "originating"},
        {"file_id": "file_00bb", "origination_thread_id": "originating"}
    ]))
    .unwrap();
    let duplicate = report(Some("backing-session"), "same-report", "identical body");
    let mut sizes = BTreeMap::new();
    sizes.insert("conversations-000.json", conversation_bytes.len());
    sizes.insert("library_files.json", library.len());
    sizes.insert("file_00aa.dat", duplicate.len());
    sizes.insert("file_00bb.dat", duplicate.len());
    let manifest_bytes = manifest(
        &["conversations-000.json"],
        &["library_files.json"],
        &["file_00aa.dat", "file_00bb.dat"],
        &sizes,
    );
    let zip_path = root.path().join("input.zip");
    archive(
        &zip_path,
        &[
            ("export_manifest.json", &manifest_bytes),
            ("conversations-000.json", &conversation_bytes),
            ("library_files.json", &library),
            ("file_00aa.dat", &duplicate),
            ("file_00bb.dat", &duplicate),
        ],
    );

    let bundle = root.path().join("bundle");
    let output = run(&[
        "export".to_owned(),
        "originating".to_owned(),
        "--input".to_owned(),
        zip_path.display().to_string(),
        "--evidence".to_owned(),
        "--bundle".to_owned(),
        bundle.display().to_string(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json_path = fs::read_dir(&bundle)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let evidence = json_path.with_extension("evidence");
    let evidence_manifest: Value =
        serde_json::from_slice(&fs::read(evidence.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(evidence_manifest["gaps"], json!([]));
    assert_eq!(
        evidence_manifest["associations"],
        json!([
            {"member": "file_00aa.dat", "named_by": ["originating_conversation"], "copied": true},
            {"member": "file_00bb.dat", "named_by": ["originating_conversation"], "copied": true}
        ])
    );
    let files = evidence_manifest["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(files[1]["file"], files[2]["file"]);
    assert_eq!(
        fs::read(evidence.join(files[1]["file"].as_str().unwrap())).unwrap(),
        duplicate
    );
    assert!(!evidence.read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".partial")));
}

#[test]
fn manifest_gaps_are_explicit_and_only_an_exact_occurrence_can_be_read() {
    let root = TempRoot::new("manifest-gap");
    let body = conversation("known", "known body");
    fs::write(root.path().join("conversations-000.json"), &body).unwrap();
    let mut sizes = BTreeMap::new();
    sizes.insert("conversations-000.json", body.len());
    sizes.insert("conversations-001.json", 99);
    fs::write(
        root.path().join("export_manifest.json"),
        manifest(
            &["conversations-000.json", "conversations-001.json"],
            &[],
            &[],
            &sizes,
        ),
    )
    .unwrap();

    let listed = successful_json(run(&input_args("list", root.path())));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["id"], "known");
    assert_eq!(listed["scan_truncated"], true);
    assert!(listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry.as_str().unwrap().contains("conversations-001.json")));
    let occurrence = listed["sessions"][0]["occurrence"].as_str().unwrap();

    let mut by_id = input_args("show", root.path());
    by_id.splice(1..1, ["known".to_owned()]);
    let rejected = run(&by_id);
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains("incomplete"), "{error}");
    assert!(error.contains("--occurrence"), "{error}");

    let mut exact = input_args("show", root.path());
    exact.splice(1..1, ["--occurrence".to_owned(), occurrence.to_owned()]);
    let shown = successful_json(run(&exact));
    assert_eq!(shown["session"]["id"], "known");
    assert_eq!(shown["truncated"], true);
    assert!(shown["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|note| note.as_str().unwrap().contains("conversations-001.json")));

    let mismatch_root = TempRoot::new("manifest-mismatch");
    fs::write(mismatch_root.path().join("conversations-000.json"), &body).unwrap();
    let mut mismatch_sizes = BTreeMap::new();
    mismatch_sizes.insert("conversations-000.json", body.len() + 1);
    fs::write(
        mismatch_root.path().join("export_manifest.json"),
        manifest(&["conversations-000.json"], &[], &[], &mismatch_sizes),
    )
    .unwrap();
    let mismatch = run(&input_args("list", mismatch_root.path()));
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("size mismatch"));
}

#[test]
fn incomplete_framing_is_reachable_by_occurrence_and_invalid_cursors_fail() {
    let root = TempRoot::new("framing");
    let input = root.path().join("partial.json");
    fs::write(
        &input,
        br#"[{"id":"partial","current_node":"message","mapping":{"message":{"parent":null,"message":{"id":"message","author":{"role":"assistant"},"content":{"parts":["body"]}}}}}, !"#,
    )
    .unwrap();
    let listed = successful_json(run(&input_args("list", &input)));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["scan_truncated"], true);
    let occurrence = listed["sessions"][0]["occurrence"].as_str().unwrap();

    let mut by_id = input_args("show", &input);
    by_id.splice(1..1, ["partial".to_owned()]);
    assert!(!run(&by_id).status.success());

    let mut by_title = input_args("show", &input);
    by_title.splice(1..1, ["--title".to_owned(), "partial".to_owned()]);
    let by_title = run(&by_title);
    assert!(!by_title.status.success());
    assert!(String::from_utf8_lossy(&by_title.stderr).contains("incomplete"));

    let mut exact = input_args("show", &input);
    exact.splice(1..1, ["--occurrence".to_owned(), occurrence.to_owned()]);
    let shown = successful_json(run(&exact));
    assert_eq!(shown["truncated"], true);
    assert!(!shown["read"]["gaps"].as_array().unwrap().is_empty());
    assert!(shown["notes"].as_array().unwrap().iter().any(|note| {
        note.as_str()
            .unwrap()
            .contains("structural synchronization")
    }));

    let mut invalid = input_args("list", &input);
    invalid.extend([
        "--after-occurrence".to_owned(),
        "input:v2:00:00:00:not-a-number".to_owned(),
    ]);
    let invalid = run(&invalid);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("occurrence"));
}

#[test]
fn escaped_keys_decode_without_resynchronizing_malformed_roots() {
    let root = TempRoot::new("escaped");
    let valid = root.path().join("escaped.json");
    fs::write(
        &valid,
        br#"{"\u0063onversations":[{"context_uuid":"escaped","entries":[{"entry_uuid":"entry","query":"question","answer":"answer"}]}],"a\"b":"quoted-key","slash\\key":"backslash-key"}"#,
    )
    .unwrap();
    let listed = successful_json(run(&input_args("list", &valid)));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["id"], "escaped");

    let trailing = root.path().join("trailing.json");
    let mut trailing_bytes = fs::read(&valid).unwrap();
    trailing_bytes.extend_from_slice(b", !");
    fs::write(&trailing, trailing_bytes).unwrap();
    let listed = successful_json(run(&input_args("list", &trailing)));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["scan_truncated"], true);
    assert!(listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| { entry.as_str().unwrap().contains("unexpected trailing byte") }));

    let malformed = root.path().join("malformed-key.json");
    fs::write(&malformed, br#"{"bad\uZZZZ":[]}"#).unwrap();
    let malformed = run(&input_args("list", &malformed));
    assert!(!malformed.status.success());
    assert!(String::from_utf8_lossy(&malformed.stderr).contains("invalid JSON object key"));

    let ambiguous = root.path().join("ambiguous.json");
    fs::write(
        &ambiguous,
        br#"{"context_uuid":"ambiguous","entries":[],"mapping":{}}"#,
    )
    .unwrap();
    let ambiguous = run(&input_args("list", &ambiguous));
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("both"));
}

#[test]
fn perplexity_entry_metadata_stays_on_each_entry() {
    let root = TempRoot::new("per-entry");
    let input = root.path().join("per-entry.json");
    fs::write(
        &input,
        serde_json::to_vec(&json!({
            "conversations": [{
                "context_uuid": "per-entry",
                "context_title": "Synthetic",
                "entries": [
                    {"entry_uuid":"e1","query":"q1","answer":"a1","engine_mode":"first-mode","query_status":"FIRST","label":"first-label"},
                    {"entry_uuid":"e2","query":"q2","answer":"a2","engine_mode":"second-mode","query_status":"SECOND","label":"second-label"},
                    {"entry_uuid":"e3","query":"q3","answer":"a3","engine_mode":"","query_status":null,"label":null}
                ]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut show = input_args("show", &input);
    show.splice(1..1, ["per-entry".to_owned()]);
    let shown = successful_json(run(&show));
    assert!(shown["session"]["metadata"].get("engine").is_none());
    assert!(shown["session"]["metadata"].get("status").is_none());
    assert!(shown["session"]["metadata"].get("label").is_none());
    let turns = shown["turns"].as_array().unwrap();
    assert_eq!(turns[0]["metadata"]["engine"], "first-mode");
    assert_eq!(turns[0]["metadata"]["status"], "FIRST");
    assert_eq!(turns[0]["metadata"]["label"], "first-label");
    assert_eq!(
        turns[0]["metadata"]["source_fields"]["engine"],
        "/entries/0/engine_mode"
    );
    assert_eq!(turns[1]["metadata"]["engine"], "first-mode");
    assert_eq!(turns[2]["metadata"]["engine"], "second-mode");
    assert_eq!(turns[2]["metadata"]["status"], "SECOND");
    assert_eq!(turns[2]["metadata"]["label"], "second-label");
    assert_eq!(turns[4]["metadata"]["engine"], "");
    assert!(turns[4]["metadata"].get("status").is_none());
    assert_eq!(turns[0]["ts"], Value::Null);
    assert!(turns[1].get("ts").is_none());
}

#[test]
fn homogeneous_content_parts_use_the_shared_bound_and_empty_coverage() {
    let root = TempRoot::new("parts");
    let input = root.path().join("parts.json");
    let parts = (0..129)
        .map(|index| format!("part-{index}"))
        .collect::<Vec<_>>();
    let body = json!([{
        "id": "parts",
        "current_node": "message",
        "mapping": {
            "message": {
                "parent": null,
                "message": {
                    "id": "message",
                    "author": {"role": "assistant"},
                    "content": {"parts": parts}
                }
            }
        }
    }]);
    fs::write(&input, serde_json::to_vec(&body).unwrap()).unwrap();
    let mut show = input_args("show", &input);
    show.splice(1..1, ["parts".to_owned()]);
    let shown = successful_json(run(&show));
    assert_eq!(shown["turns"][0]["parts"].as_array().unwrap().len(), 128);
    assert_eq!(shown["turns"][0]["coverage"]["retained_parts"], 128);
    assert_eq!(shown["turns"][0]["coverage"]["omitted_parts"], 1);
    assert_eq!(
        shown["turns"][0]["coverage"]["omitted_reason"],
        "part-count-bound"
    );
    assert!(!shown["turns"][0]["text"]
        .as_str()
        .unwrap()
        .contains("part-128"));

    let empty = root.path().join("empty.json");
    let empty_body = json!([{
        "id": "empty",
        "messages": [{"role":"assistant","content":{"parts":[]}}]
    }]);
    fs::write(&empty, serde_json::to_vec(&empty_body).unwrap()).unwrap();
    let mut empty_show = input_args("show", &empty);
    empty_show.splice(1..1, ["empty".to_owned()]);
    let shown = successful_json(run(&empty_show));
    assert!(shown["turns"].as_array().unwrap().is_empty());
}

#[cfg(feature = "zip")]
#[test]
fn source_and_decoded_budgets_cover_archive_metadata_and_reader_io() {
    let root = TempRoot::new("budgets");
    let zip_path = root.path().join("metadata-heavy.zip");
    let selected = conversation("selected", "small");
    let mut members = vec![("selected.json", selected.as_slice())];
    let unrelated = b"ignored";
    let names = (0..32)
        .map(|index| format!("unrelated-member-{index:02}.txt"))
        .collect::<Vec<_>>();
    for name in &names {
        members.push((name.as_str(), unrelated.as_slice()));
    }
    archive(&zip_path, &members);
    let mut args = input_args("list", &zip_path);
    args.extend(["--scan-bytes".to_owned(), "256".to_owned()]);
    let output = run(&args);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("scan budget"));

    let jsonl = root.path().join("decoded-bound.jsonl");
    let first = serde_json::to_vec(&json!({
        "id": "first",
        "messages": [{"role":"assistant","content":"first"}]
    }))
    .unwrap();
    let mut bytes = first;
    bytes.extend(std::iter::repeat_n(b' ', 1024));
    fs::write(&jsonl, bytes).unwrap();
    let mut args = input_args("list", &jsonl);
    args.extend(["--decoded-bytes".to_owned(), "256".to_owned()]);
    let listed = successful_json(run(&args));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["scan_truncated"], true);
    assert!(listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry.as_str().unwrap().contains("decoded")));
}

fn dated_conversation(id: &str, update_time: u64) -> Value {
    json!({
        "id": id,
        "title": id,
        "update_time": update_time,
        "current_node": "message",
        "mapping": {
            "message": {
                "parent": null,
                "message": {
                    "id": format!("{id}-message"),
                    "author": {"role": "assistant"},
                    "content": {"parts": [id]}
                }
            }
        }
    })
}

fn listed_ids(listing: &Value) -> Vec<&str> {
    listing["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["id"].as_str().unwrap())
        .collect()
}

fn with(mut arguments: Vec<String>, extra: &[&str]) -> Vec<String> {
    arguments.extend(extra.iter().map(|argument| (*argument).to_owned()));
    arguments
}

#[test]
fn supplied_listing_orders_before_its_limit_and_continues_in_that_order() {
    let root = TempRoot::new("ordering");
    let input = root.path().join("ordered.json");
    let records = json!([
        dated_conversation("older", 1_000),
        dated_conversation("newer", 3_000),
        dated_conversation("middle", 2_000),
    ]);
    fs::write(&input, serde_json::to_vec(&records).unwrap()).unwrap();

    let all = successful_json(run(&input_args("list", &input)));
    assert_eq!(listed_ids(&all), ["newer", "middle", "older"]);

    let first = successful_json(run(&with(input_args("list", &input), &["--limit", "1"])));
    assert_eq!(listed_ids(&first), ["newer"]);
    let cursor = first["sessions"][0]["occurrence"].as_str().unwrap();
    let next = successful_json(run(&with(
        input_args("list", &input),
        &["--limit", "1", "--after-occurrence", cursor],
    )));
    assert_eq!(listed_ids(&next), ["middle"]);

    let oldest = successful_json(run(&with(
        input_args("list", &input),
        &["--sort", "oldest", "--limit", "1"],
    )));
    assert_eq!(listed_ids(&oldest), ["older"]);
    let cursor = oldest["sessions"][0]["occurrence"].as_str().unwrap();
    let rest = successful_json(run(&with(
        input_args("list", &input),
        &["--sort", "oldest", "--after-occurrence", cursor],
    )));
    assert_eq!(listed_ids(&rest), ["middle", "newer"]);
}

#[test]
fn a_conversation_without_a_native_id_is_a_gap_rather_than_an_invented_identity() {
    let root = TempRoot::new("missing-id");
    let input = root.path().join("missing-id.json");
    let mut anonymous = dated_conversation("anonymous", 1_000);
    anonymous.as_object_mut().unwrap().remove("id");
    let records = json!([anonymous, dated_conversation("named", 2_000)]);
    fs::write(&input, serde_json::to_vec(&records).unwrap()).unwrap();
    let listed = successful_json(run(&input_args("list", &input)));
    assert_eq!(listed_ids(&listed), ["named"]);
    assert!(listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry
            .as_str()
            .unwrap()
            .contains("no native conversation id")));

    let exporter = root.path().join("exporter.json");
    let body = json!({"messages": [{"role": "assistant", "content": "body"}]});
    fs::write(&exporter, serde_json::to_vec(&body).unwrap()).unwrap();
    let rejected = run(&input_args("list", &exporter));
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("no native conversation id"));
}

#[test]
fn a_record_without_a_native_id_does_not_block_lookup_by_id() {
    let root = TempRoot::new("identity-coverage");
    let input = root.path().join("missing-id.json");
    let mut anonymous = dated_conversation("anonymous", 1_000);
    anonymous.as_object_mut().unwrap().remove("id");
    let records = json!([anonymous, dated_conversation("named", 2_000)]);
    fs::write(&input, serde_json::to_vec(&records).unwrap()).unwrap();
    let show = |input: &Path, selector: &[&str], extra: &[&str]| {
        let mut arguments = input_args("show", input);
        arguments.splice(1..1, selector.iter().map(|argument| (*argument).to_owned()));
        run(&with(arguments, extra))
    };

    let shown = successful_json(show(&input, &["named"], &[]));
    assert_eq!(shown["session"]["id"], "named");

    let absent = show(&input, &["absent"], &[]);
    assert!(!absent.status.success());
    let stderr = String::from_utf8_lossy(&absent.stderr);
    assert!(stderr.contains("session absent was not found"), "{stderr}");

    // The ID-less record may still carry the title being asked for.
    let titled = show(&input, &["--title", "named"], &[]);
    assert!(!titled.status.success());
    let stderr = String::from_utf8_lossy(&titled.stderr);
    assert!(stderr.contains("incomplete lookup"), "{stderr}");

    // A skipped record was never read, so its ID may be the one asked for.
    let skipped = root.path().join("skipped.json");
    let mut oversized = dated_conversation("oversized", 1_000);
    oversized["mapping"]["message"]["message"]["content"]["parts"] = json!(["x".repeat(4_096)]);
    let records = json!([oversized, dated_conversation("named", 2_000)]);
    fs::write(&skipped, serde_json::to_vec(&records).unwrap()).unwrap();
    let refused = show(&skipped, &["named"], &["--record-bytes", "1024"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("cannot prove that session named is unique"),
        "{stderr}"
    );
}

#[test]
fn a_named_input_that_does_not_exist_is_an_error() {
    let root = TempRoot::new("missing-path");
    let missing = root.path().join("absent.json");
    let mut show = input_args("show", &missing);
    show.splice(1..1, ["absent".to_owned()]);
    for arguments in [input_args("list", &missing), show] {
        let output = run(&arguments);
        assert!(!output.status.success(), "{arguments:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("does not exist"), "{error}");
    }
}

#[test]
fn an_unreached_id_under_incomplete_discovery_is_not_reported_absent() {
    let root = TempRoot::new("resident-unreached");
    let input = root.path().join("many.json");
    let records = (0..50_u64)
        .map(|index| {
            let mut record = dated_conversation(&format!("c{index:03}"), 1_000 + index);
            record["mapping"]["message"]["message"]["content"]["parts"] = json!(["x".repeat(200)]);
            record
        })
        .collect::<Vec<_>>();
    fs::write(&input, serde_json::to_vec(&records).unwrap()).unwrap();

    let listed = successful_json(run(&with(
        input_args("list", &input),
        &["--resident-bytes", "4096", "--limit", "100"],
    )));
    let ids = listed_ids(&listed);
    assert!(!ids.is_empty());
    assert!(!ids.contains(&"c049"));

    let mut show = with(input_args("show", &input), &["--resident-bytes", "4096"]);
    show.splice(1..1, ["c049".to_owned()]);
    let output = run(&show);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("incomplete"), "{error}");
    assert!(!error.contains("was not found"), "{error}");
}

#[test]
fn empty_and_null_perplexity_fields_neither_request_nor_close() {
    let root = TempRoot::new("perplexity-null");
    let input = root.path().join("unanswered.json");
    let body = json!({"conversations": [{
        "context_uuid": "unanswered",
        "entries": [
            {"entry_uuid": "e1", "query": "asked", "answer": null},
            {"entry_uuid": "e2", "query": "", "answer": ""}
        ]
    }]});
    fs::write(&input, serde_json::to_vec(&body).unwrap()).unwrap();

    let mut show = input_args("show", &input);
    show.splice(1..1, ["unanswered".to_owned()]);
    let shown = successful_json(run(&show));
    let turns = shown["turns"].as_array().unwrap();
    let kinds = turns
        .iter()
        .map(|turn| turn["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["operator", "unknown", "unknown", "unknown"]);
    assert_eq!(turns[1]["parts"][0]["native_kind"], "null");
    assert_eq!(turns[2]["parts"][0]["kind"], "text");

    let endings = successful_json(run(&input_args("endings", &input)));
    assert_eq!(
        endings["endings"][0]["facts"],
        json!(["operator-turn-after-assistant"])
    );
}

#[cfg(feature = "zip")]
#[test]
fn records_from_a_member_that_fails_verification_are_withheld() {
    let root = TempRoot::new("checksum");
    let zip_path = root.path().join("corrupt.zip");
    let mut writer = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("kept.json", stored).unwrap();
    writer
        .write_all(&conversation("kept", "intact member"))
        .unwrap();
    let damaged = serde_json::to_vec(&json!([
        {"id": "first-damaged", "messages": [{"role": "assistant", "content": "one"}]},
        {"id": "second-damaged", "messages": [{"role": "assistant", "content": "two"}]}
    ]))
    .unwrap();
    writer.start_file("damaged.json", stored).unwrap();
    writer.write_all(&damaged).unwrap();
    writer.finish().unwrap();

    // Alter one stored byte without breaking the JSON, so only the checksum
    // can tell the parsed records are not the archived ones.
    let mut bytes = fs::read(&zip_path).unwrap();
    let at = bytes
        .windows(b"second-damaged".len())
        .position(|window| window == b"second-damaged")
        .unwrap();
    bytes[at] = b'S';
    fs::write(&zip_path, bytes).unwrap();

    let listed = successful_json(run(&input_args("list", &zip_path)));
    assert_eq!(listed_ids(&listed), ["kept"]);
    assert_eq!(listed["scan_truncated"], true);
    assert!(listed["unsearched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry.as_str().unwrap().contains("failed verification")));
}

#[test]
fn standalone_and_collection_records_export_matching_source_digests() {
    use sha2::{Digest, Sha256};
    let root = TempRoot::new("standalone-digests");
    let record: Value = serde_json::from_slice(&conversation("record", "fixture content")).unwrap();
    let mut record = record[0].clone();
    for metadata in [
        Value::Null,
        json!({}),
        json!({"padding": "x".repeat(70 * 1024)}),
    ] {
        record["mapping"]["message"]["message"]["metadata"] = metadata;
        for shape in [
            record.clone(),
            json!([record]),
            json!({"conversations": [record]}),
        ] {
            for pretty in [false, true] {
                let bytes = if pretty {
                    serde_json::to_vec_pretty(&shape).unwrap()
                } else {
                    serde_json::to_vec(&shape).unwrap()
                };
                let bytes = if shape.is_object() && shape.get("conversations").is_none() {
                    [b"{\"probe\":2e1,".as_slice(), &bytes[1..]].concat()
                } else {
                    bytes
                };
                let input = root.path().join("input.json");
                let source = [b" \n".as_slice(), &bytes, b" \n".as_slice()].concat();
                fs::write(&input, &source).unwrap();
                let bundle = root.path().join("bundle");
                let exported = run(&[
                    "export".to_owned(),
                    "record".to_owned(),
                    "--input".to_owned(),
                    input.display().to_string(),
                    "--bundle".to_owned(),
                    bundle.display().to_string(),
                    "--evidence".to_owned(),
                ]);
                assert!(
                    exported.status.success(),
                    "{}",
                    String::from_utf8_lossy(&exported.stderr)
                );
                let json = fs::read_dir(&bundle)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| {
                        path.extension()
                            .is_some_and(|extension| extension == "json")
                    })
                    .unwrap();
                let projection: Value = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
                let evidence = json.with_extension("evidence");
                let manifest: Value =
                    serde_json::from_slice(&fs::read(evidence.join("manifest.json")).unwrap())
                        .unwrap();
                assert_eq!(manifest["gaps"], json!([]), "{manifest}");
                let files = manifest["files"].as_array().unwrap();
                assert_eq!(files.len(), 1);
                let span = &projection["read"]["records"][0];
                let expected = &source[span["start"].as_u64().unwrap() as usize
                    ..span["end"].as_u64().unwrap() as usize];
                let copied = fs::read(evidence.join(files[0]["file"].as_str().unwrap())).unwrap();
                assert_eq!(copied, expected);
                assert_eq!(files[0]["bytes"], expected.len());
                let digest = format!("{:x}", Sha256::digest(expected));
                assert_eq!(files[0]["sha256"], digest);
                assert_eq!(projection["read"]["record_sha256"][0], digest);
                assert_eq!(manifest["input"]["bytes"], source.len());
                assert_eq!(
                    manifest["input"]["sha256"],
                    format!("{:x}", Sha256::digest(&source))
                );
                fs::remove_dir_all(&bundle).unwrap();
            }
        }
    }
}

fn input_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../tapes-core/tests/fixtures/input")
        .join(name)
}

#[test]
fn chatgpt_exporter_json_normalizes_all_elements_tools_visuals_and_hidden_turns() {
    let root = TempRoot::new("chatgpt-exporter-rich-elements");
    let fixture = input_fixture(
        "ChatGPT_2026-12-01T10_00_00.000Z_Visual_And_Tool_Elements_fixture-rich-elements.json",
    );

    let mut show_args = input_args("show", &fixture);
    show_args.splice(1..1, ["fixture-rich-elements".to_owned()]);
    let shown = successful_json(run(&show_args));
    assert_eq!(shown["content"]["unknown"], 0, "{shown}");
    assert_eq!(shown["content"]["unsupported"], 0, "{shown}");

    let turns = shown["turns"].as_array().unwrap();
    let hidden = turns
        .iter()
        .find(|t| t["native_id"] == "m-hidden-dup")
        .expect("hidden turn retained on full transcript");
    assert_eq!(hidden["kind"], "ambient");

    let final_turn = turns
        .iter()
        .find(|t| t["native_id"] == "m-final")
        .expect("visible final assistant turn");
    assert_eq!(final_turn["kind"], "assistant");
    assert_eq!(final_turn["model"]["id"], "gpt-6-2-thinking");
    assert_eq!(final_turn["model"]["variant"], "max");
    let final_text = final_turn["text"].as_str().unwrap();
    assert!(
        final_text.contains("[Orchestration Spec](https://docs.example.test/spec)"),
        "resolved <Cite> link missing: {final_text}"
    );
    assert!(
        final_text.contains("```svg\n<svg ")
            && final_text.contains("xmlns=\"http://www.w3.org/2000/svg\"")
            && final_text.contains("Node 1")
            && final_text.contains("Node 2")
            && final_text.contains("Node 3"),
        "expanded SVG diagram missing: {final_text}"
    );
    assert!(
        final_text.contains("fill-opacity=\".12\"")
            && final_text.contains("stroke-width=\"1.5\"")
            && final_text.contains("font-size=\"11\"")
            && final_text.contains("text-anchor=\"middle\""),
        "normalized SVG attributes missing: {final_text}"
    );
    assert!(
        final_text.contains("pub fn keep_generics(v: Option<Vec<String>>)"),
        "fenced Rust generics must remain intact: {final_text}"
    );
    assert!(
        final_text.contains("All calls must stay bounded."),
        "WritingBlock excerpt missing: {final_text}"
    );
    assert!(
        final_text.contains("Which runtime?"),
        "ask_user_input projection missing: {final_text}"
    );
    assert!(
        final_text.contains("HQ"),
        "map_widget projection missing: {final_text}"
    );
    for raw_tag in [
        "{#each",
        "<Cite",
        "<box",
        "<Chart",
        "<WritingBlock",
        "<AsyncImage",
        "\u{e200}",
    ] {
        assert!(
            !final_text.contains(raw_tag),
            "leftover raw marker {raw_tag:?} in final text"
        );
    }

    // Visually hidden duplicate turn does not duplicate its SVG into top-level artifacts.
    let artifacts = shown["artifacts"].as_array().unwrap();
    let svg_artifacts: Vec<&Value> = artifacts.iter().filter(|a| a["kind"] == "svg").collect();
    assert_eq!(svg_artifacts.len(), 1, "{artifacts:?}");
    let svg_body = svg_artifacts[0]["body"]["text"].as_str().unwrap();
    assert!(svg_body.contains("Node 3") && !svg_body.contains("{#each"));
    let art_kinds: Vec<&str> = artifacts
        .iter()
        .filter_map(|a| a["kind"].as_str())
        .collect();
    for expected in [
        "openai-attachment",
        "tether-quote",
        "computer-state",
        "openai-canvas",
        "svg",
        "chart",
        "writing-block",
        "image",
    ] {
        assert!(
            art_kinds.contains(&expected),
            "expected artifact kind {expected} in {art_kinds:?}"
        );
    }

    // --exchange excludes tool calls, reasoning, and visually hidden ambient duplicates.
    let mut exchange_args = input_args("show", &fixture);
    exchange_args.splice(
        1..1,
        ["fixture-rich-elements".to_owned(), "--exchange".to_owned()],
    );
    let exchange = successful_json(run(&exchange_args));
    let exchange_turns = exchange["turns"].as_array().unwrap();
    assert_eq!(exchange_turns.len(), 2, "{exchange_turns:?}");
    assert_eq!(exchange_turns[0]["native_id"], "m-user-1");
    assert_eq!(exchange_turns[1]["native_id"], "m-final");

    // events pairs tool calls and results with named tools.
    let mut event_args = input_args("events", &fixture);
    event_args.splice(1..1, ["fixture-rich-elements".to_owned()]);
    let events = successful_json(run(&event_args));
    assert!(
        events["pairs"]["complete"].as_u64().unwrap() >= 3,
        "{events}"
    );
    let event_names: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(event_names.contains(&"web.run"), "{event_names:?}");
    assert!(event_names.contains(&"python"), "{event_names:?}");
    assert!(
        event_names.contains(&"canmore.create_textdoc"),
        "{event_names:?}"
    );

    // Bundle + evidence export keeps .context.md clean and names every tool in .trace.md.
    let bundle = root.path().join("bundle");
    let exported = run(&[
        "export".to_owned(),
        "fixture-rich-elements".to_owned(),
        "--input".to_owned(),
        fixture.display().to_string(),
        "--bundle".to_owned(),
        bundle.display().to_string(),
        "--evidence".to_owned(),
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let mut context_body = String::new();
    let mut trace_body = String::new();
    for entry in fs::read_dir(&bundle).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if name.ends_with(".context.md") {
            context_body = fs::read_to_string(&path).unwrap();
        } else if name.ends_with(".trace.md") {
            trace_body = fs::read_to_string(&path).unwrap();
        }
    }
    assert!(!context_body.contains("Duplicate hidden tail."));
    assert!(!context_body.contains("print(2 + 2)"));
    assert!(context_body.contains("```svg"));
    assert!(!trace_body.contains("## tool: unnamed"));
    assert!(trace_body.contains("## tool: web.run"));
}

#[test]
fn chatgpt_exporter_markdown_and_html_preserve_identity_evidence_and_ignore_unrelated_docs() {
    let root = TempRoot::new("chatgpt-exporter-md-html");
    let md_fixture =
        input_fixture("ChatGPT_2026-12-01T10_05_00.000Z_Markdown_Export_fixture-md-export.md");
    let html_fixture =
        input_fixture("ChatGPT_2026-12-01T10_10_00.000Z_HTML_Export_fixture-html-export.html");

    // Standalone Markdown and HTML reads and verbatim --evidence extensions.
    for (fixture, id, expected_repr, expected_ext, expected_text) in [
        (
            &md_fixture,
            "fixture-md-export",
            "chatgpt-exporter-markdown",
            ".md",
            "Example header inside a code fence stays part of the assistant turn.",
        ),
        (
            &html_fixture,
            "fixture-html-export",
            "chatgpt-exporter-html",
            ".html",
            "fn check(x: Option<u32>) -> u32 { x.unwrap_or(0) }",
        ),
    ] {
        let mut show_args = input_args("show", fixture);
        show_args.splice(1..1, [id.to_owned()]);
        let shown = successful_json(run(&show_args));
        assert_eq!(shown["session"]["id"], id);
        assert_eq!(shown["session"]["source"]["representation"], expected_repr);
        assert_eq!(shown["session"]["model"]["id"], "gpt-5-6-thinking");
        let turns = shown["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3, "{turns:?}");
        assert_eq!(turns[0]["kind"], "operator");
        assert_eq!(turns[1]["kind"], "reasoning");
        assert_eq!(turns[2]["kind"], "assistant");
        assert!(
            turns[2]["text"].as_str().unwrap().contains(expected_text),
            "{}",
            turns[2]["text"]
        );

        let bundle = root.path().join(format!("bundle-{id}"));
        let exported = run(&[
            "export".to_owned(),
            id.to_owned(),
            "--input".to_owned(),
            fixture.display().to_string(),
            "--bundle".to_owned(),
            bundle.display().to_string(),
            "--evidence".to_owned(),
        ]);
        assert!(
            exported.status.success(),
            "{}",
            String::from_utf8_lossy(&exported.stderr)
        );
        let json_path = fs::read_dir(&bundle)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let evidence = json_path.with_extension("evidence");
        let manifest: Value =
            serde_json::from_slice(&fs::read(evidence.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["gaps"], json!([]));
        let copied_name = manifest["files"][0]["file"].as_str().unwrap();
        assert!(copied_name.ends_with(expected_ext), "{copied_name}");
        assert_eq!(
            fs::read(evidence.join(copied_name)).unwrap(),
            fs::read(fixture).unwrap()
        );

        // Declared --input-format openai never falls back to Markdown or HTML.
        let refused = run(&with(
            input_args("list", fixture),
            &["--input-format", "openai"],
        ));
        assert!(!refused.status.success());
    }

    // Mixed directory: unrelated README.md and OpenAI chat.html are silently ignored under auto.
    let mixed = root.path().join("mixed");
    fs::create_dir(&mixed).unwrap();
    fs::copy(&md_fixture, mixed.join("export.md")).unwrap();
    fs::copy(&html_fixture, mixed.join("export.html")).unwrap();
    fs::write(
        mixed.join("README.md"),
        "# Project Notes\n\nOrdinary documentation file.\n",
    )
    .unwrap();
    fs::write(
        mixed.join("chat.html"),
        "<!DOCTYPE html><html><body><div id=\"root\"></div><script>var jsonData = [];</script></body></html>",
    )
    .unwrap();
    let listed = successful_json(run(&input_args("list", &mixed)));
    let mut ids = listed_ids(&listed);
    ids.sort();
    assert_eq!(ids, ["fixture-html-export", "fixture-md-export"]);
    assert_eq!(listed["unsearched"], json!([]));

    // Prompt-headings mode parses without leaking synthetic `# Prompt` titles.
    let prompt_md = root.path().join("prompt-headings.md");
    fs::write(
        &prompt_md,
        "---\ntitle: Prompt Mode\nsource: https://chat.openai.com/share/share-42\nmodel:  (bidi)\n---\n\n# Prompt Mode\n\n# Question one\n\n**You:**\n\nPing\n\n**ChatGPT:**\n\nPong\n\n# Question two\n\n**You:**\n\nDone\n\n**ChatGPT:**\n\nYes\n",
    )
    .unwrap();
    let mut prompt_show = input_args("show", &prompt_md);
    prompt_show.splice(1..1, ["share-42".to_owned()]);
    let prompt_shown = successful_json(run(&prompt_show));
    assert_eq!(prompt_shown["session"]["model"]["id"], "bidi");
    let prompt_turns = prompt_shown["turns"].as_array().unwrap();
    assert_eq!(prompt_turns.len(), 4);
    assert_eq!(prompt_turns[1]["text"], "Pong");
    assert_eq!(prompt_turns[2]["text"], "Done");

    // Missing `source` URL produces an explicit missing-native-id gap, never a filename ID.
    let no_id_md = root.path().join("no-source.md");
    fs::write(
        &no_id_md,
        "# No ID\n\n#### You:\n\nHi\n\n#### ChatGPT:\n\nHello\n",
    )
    .unwrap();
    let rejected = run(&input_args("list", &no_id_md));
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("no native conversation id"));
}

#[cfg(feature = "zip")]
#[test]
fn chatgpt_exporter_markdown_and_html_zip_archives_skip_oversized_unrelated_html() {
    let root = TempRoot::new("chatgpt-exporter-zip-md-html");
    let md_bytes = fs::read(input_fixture(
        "ChatGPT_2026-12-01T10_05_00.000Z_Markdown_Export_fixture-md-export.md",
    ))
    .unwrap();
    let html_bytes = fs::read(input_fixture(
        "ChatGPT_2026-12-01T10_10_00.000Z_HTML_Export_fixture-html-export.html",
    ))
    .unwrap();
    let zip_path = root.path().join("chatgpt-exporter-bundle.zip");
    {
        let file = fs::File::create(&zip_path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file("export.md", options).unwrap();
        archive.write_all(&md_bytes).unwrap();
        archive.start_file("assets/diagram.png", options).unwrap();
        archive.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        archive.start_file("export.html", options).unwrap();
        archive.write_all(&html_bytes).unwrap();
        // Oversized official OpenAI chat.html (> 4 KiB record-bytes bound used below).
        archive.start_file("chat.html", options).unwrap();
        archive
            .write_all(
                format!(
                    "<!DOCTYPE html><html><body><script>var jsonData = \"{}\";</script></body></html>",
                    "x".repeat(8192)
                )
                .as_bytes(),
            )
            .unwrap();
        archive.finish().unwrap();
    }

    let listed = successful_json(run(&with(
        input_args("list", &zip_path),
        &["--record-bytes", "4096"],
    )));
    let mut ids = listed_ids(&listed);
    ids.sort();
    assert_eq!(ids, ["fixture-html-export", "fixture-md-export"]);
    assert_eq!(listed["unsearched"], json!([]));
    assert_eq!(listed["scan_truncated"], false);

    let bundle = root.path().join("bundle");
    let exported = run(&[
        "export".to_owned(),
        "fixture-md-export".to_owned(),
        "--input".to_owned(),
        zip_path.display().to_string(),
        "--bundle".to_owned(),
        bundle.display().to_string(),
        "--evidence".to_owned(),
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let json_path = fs::read_dir(&bundle)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let evidence = json_path.with_extension("evidence");
    let manifest: Value =
        serde_json::from_slice(&fs::read(evidence.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["gaps"], json!([]));
    let copied = manifest["files"][0]["file"].as_str().unwrap();
    assert!(copied.ends_with(".md"), "{copied}");
    assert_eq!(fs::read(evidence.join(copied)).unwrap(), md_bytes);
}

#[test]
fn events_supplied_input_isolates_from_installed_stores_and_terminates_json() {
    let root = TempRoot::new("events-supplied-isolation");
    let export = root.path().join("conversations.json");
    fs::write(&export, conversation("supplied-only-session", "hello")).unwrap();

    let codex_home = root.path().join("codex");
    let codex_dir = codex_home.join("sessions/2026/01/01");
    fs::create_dir_all(&codex_dir).unwrap();
    let installed_id = "00000000-0000-0000-0000-000000000001";
    fs::write(
        codex_dir.join(format!("rollout-2026-01-01T10-00-00-{installed_id}.jsonl")),
        include_str!(
            "fixtures/codex/rollout-2026-01-01T10-00-00-00000000-0000-0000-0000-000000000001.jsonl"
        ),
    )
    .unwrap();
    let fake_home = root.path().join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let run_isolated = |args: &[&str]| -> Output {
        let mut command = tapes();
        command.args(args);
        command.env("HOME", &fake_home);
        command.env("CODEX_HOME", &codex_home);
        command.env("CLAUDE_CONFIG_DIR", root.path().join("no-claude"));
        command.env("PI_CODING_AGENT_DIR", root.path().join("no-pi"));
        command.env("XDG_DATA_HOME", root.path().join("no-xdg"));
        command.output().unwrap()
    };

    let export_arg = export.display().to_string();

    let selection_out = run_isolated(&["events", "--input", &export_arg, "--json"]);
    assert!(
        selection_out.status.success(),
        "{}",
        String::from_utf8_lossy(&selection_out.stderr)
    );
    assert!(
        selection_out.stdout.ends_with(b"\n"),
        "multi-session events JSON must end with a trailing newline"
    );
    let selection: Value = serde_json::from_slice(&selection_out.stdout).unwrap();
    assert_eq!(selection["schema"], "tapes-events-selection/4");
    let sessions = selection["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{selection}");
    assert_eq!(sessions[0]["session"]["id"], "supplied-only-session");

    let count_out = run_isolated(&[
        "events",
        "supplied-only-session",
        "--input",
        &export_arg,
        "--count",
        "--json",
    ]);
    let counted = successful_json(count_out);
    let counted_sessions = counted["sessions"].as_array().unwrap();
    assert_eq!(counted_sessions.len(), 1, "{counted}");
    assert_eq!(
        counted_sessions[0]["session"]["id"],
        "supplied-only-session"
    );

    let installed_count = run_isolated(&[
        "events",
        installed_id,
        "--input",
        &export_arg,
        "--count",
        "--json",
    ]);
    assert!(
        !installed_count.status.success(),
        "installed session must never be readable through events --input"
    );
}
