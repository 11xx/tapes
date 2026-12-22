use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn tapes() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tapes"));
    command.env_remove("T3CODE_HOME");
    command.env("TAPES_OFFLINE", "1");
    command.env_remove("PI_SESSION_FILE");
    command
}

fn intake_fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tapes-core/tests/fixtures/intake")
}

#[test]
fn intake_describe_reports_contracts_profiles_and_zip_feature() {
    let output = tapes().args(["intake", "--describe"]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["schema"], "tapes-intake-describe/1");
    assert_eq!(doc["contracts"], serde_json::json!(["tapes-intake/1"]));
    let profile_ids: Vec<&str> = doc["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        profile_ids,
        vec![
            "openai-mapping/1",
            "chatgpt-exporter/1",
            "perplexity/1",
            "cos/1"
        ]
    );
    assert_eq!(doc["features"]["zip"], cfg!(feature = "zip"));
}

#[test]
fn intake_refuses_unknown_contract_before_opening_input() {
    let output = tapes()
        .args([
            "intake",
            "--contract",
            "tapes-intake/99",
            "--input",
            "/nonexistent/path/must/not/be/opened",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unsupported intake contract"), "{stderr}");
}

#[test]
fn intake_streams_framed_output_to_stdout() {
    let fixture = intake_fixtures_root().join("perplexity/export.json");
    let output = tapes()
        .args([
            "intake",
            "--input",
            fixture.to_str().unwrap(),
            "--input-format",
            "perplexity",
            "--contract",
            "tapes-intake/1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first_nl = output.stdout.iter().position(|&b| b == b'\n').unwrap();
    let open: Value = serde_json::from_slice(&output.stdout[..first_nl]).unwrap();
    assert_eq!(open["kind"], "open");
    assert_eq!(open["contract"], "tapes-intake/1");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("\"kind\":\"close\""), "missing close line");
}

#[test]
fn list_splits_service_and_route_and_accepts_unlimited_record_bytes() {
    let cos_dir = intake_fixtures_root().join("cos/sessions");
    let cos_out = tapes()
        .args([
            "list",
            "--input",
            cos_dir.to_str().unwrap(),
            "--input-format",
            "cos",
            "--record-bytes",
            "unlimited",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        cos_out.status.success(),
        "{}",
        String::from_utf8_lossy(&cos_out.stderr)
    );
    let cos_list: Value = serde_json::from_slice(&cos_out.stdout).unwrap();
    assert_eq!(cos_list["sessions"][0]["source"]["origin"], "cos");
    assert_eq!(cos_list["sessions"][0]["source"]["service"], "chatgpt");
    assert_eq!(cos_list["sessions"][0]["source"]["route"], "cos");

    let openai_dir = intake_fixtures_root().join("openai-official");
    let openai_out = tapes()
        .args([
            "list",
            "--input",
            openai_dir.to_str().unwrap(),
            "--input-format",
            "openai",
            "--record-bytes",
            "128MiB",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        openai_out.status.success(),
        "{}",
        String::from_utf8_lossy(&openai_out.stderr)
    );
    let openai_list: Value = serde_json::from_slice(&openai_out.stdout).unwrap();
    assert_eq!(openai_list["sessions"][0]["source"]["origin"], "openai");
    assert_eq!(openai_list["sessions"][0]["source"]["service"], "chatgpt");
    assert_eq!(
        openai_list["sessions"][0]["source"]["route"],
        "openai-export"
    );
}

#[cfg(not(feature = "zip"))]
#[test]
fn intake_without_zip_feature_explains_how_to_enable_zip() {
    let temp = tempfile::TempDir::new().unwrap();
    let zip_path = temp.path().join("sample.zip");
    std::fs::write(&zip_path, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();
    let output = tapes()
        .args(["intake", "--input", zip_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--features zip"), "{stderr}");
}
