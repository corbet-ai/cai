use std::path::Path;
use std::process::Command;

use cai::i::{ModelRow, import_with_report};

#[test]
fn cai_import_prints_valid_jsonl_matching_library() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let md_path = root.join("tests/fixtures/models_dev.json");
    let lt_path = root.join("tests/fixtures/litellm.json");
    let fetched_at = "2030-12-20T00:00:00Z";

    let output = Command::new(env!("CARGO_BIN_EXE_cai"))
        .args(["admin", "import"])
        .arg(&md_path)
        .arg(&lt_path)
        .arg(fetched_at)
        .output()
        .expect("run cai import");

    assert!(
        output.status.success(),
        "cai import failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    let rows: Vec<ModelRow> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSON line"))
        .collect();

    let md_raw = std::fs::read_to_string(&md_path).unwrap();
    let lt_raw = std::fs::read_to_string(&lt_path).unwrap();
    let expected = import_with_report(&md_raw, &lt_raw, fetched_at).unwrap();

    assert_eq!(rows, expected.rows);
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r.fetched_at == fetched_at));
}

#[test]
fn cai_import_fails_on_invalid_json() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.json");
    let ok = dir.path().join("ok.json");
    std::fs::write(&bad, "not json").unwrap();
    std::fs::write(&ok, "{}").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cai"))
        .args(["admin", "import"])
        .arg(&bad)
        .arg(&ok)
        .arg("2030-12-20T00:00:00Z")
        .output()
        .expect("run cai import");

    assert!(!output.status.success());
}
