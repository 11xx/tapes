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

#[cfg(feature = "zip")]
#[test]
fn list_and_intake_auto_classify_chatgpt_exporter_and_openai_zips() {
    use std::io::Write as _;

    let temp = tempfile::TempDir::new().unwrap();
    let mapping_bytes = br#"[{"conversation_id":"conv-cli-auto-1","id":"conv-cli-auto-1","title":"CLI Auto ZIP","create_time":1765000000.0,"update_time":1765000060.0,"current_node":"n1","mapping":{"root":{"id":"root","parent":null,"children":["n1"],"message":null},"n1":{"id":"n1","parent":"root","children":[],"message":{"id":"n1","author":{"role":"user"},"create_time":1765000010.0,"content":{"content_type":"text","parts":["hello"]}}}}}]"#;

    let exporter_zip = temp.path().join("extension-export.zip");
    {
        let file = std::fs::File::create(&exporter_zip).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        writer
            .start_file("chatgpt-export-2026-12.json", opts)
            .unwrap();
        writer.write_all(mapping_bytes).unwrap();
        writer.finish().unwrap();
    }

    let list_out = tapes()
        .args([
            "list",
            "--input",
            exporter_zip.to_str().unwrap(),
            "--input-format",
            "auto",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "{}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_doc: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(
        list_doc["sessions"][0]["source"]["route"],
        "chatgpt-exporter"
    );

    let intake_out = tapes()
        .args([
            "intake",
            "--input",
            exporter_zip.to_str().unwrap(),
            "--input-format",
            "auto",
        ])
        .output()
        .unwrap();
    assert!(
        intake_out.status.success(),
        "{}",
        String::from_utf8_lossy(&intake_out.stderr)
    );
    let mut idx = 0usize;
    let mut conv_route = None;
    let mut conv_profile = None;
    while idx < intake_out.stdout.len() {
        let nl = intake_out.stdout[idx..]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap()
            + idx;
        let ev: Value = serde_json::from_slice(&intake_out.stdout[idx..nl]).unwrap();
        idx = nl + 1;
        if ev["kind"] == "object" {
            let n = ev["bytes"].as_u64().unwrap() as usize;
            idx += n + 1;
        } else if ev["kind"] == "conversation" {
            conv_route = ev["route"].as_str().map(str::to_owned);
            conv_profile = ev["profile"].as_str().map(str::to_owned);
        }
    }
    assert_eq!(conv_route.as_deref(), Some("chatgpt-exporter"));
    assert_eq!(conv_profile.as_deref(), Some("chatgpt-exporter/1"));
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
