use std::process::Command;

use cai::caif::{self, Allowance};

#[test]
fn cai_farm_lists_and_filters_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("farm.toml");
    std::fs::write(&path, caif::EMBEDDED_CATALOG).unwrap();
    let all = caif::load(&path).unwrap();

    let out_all = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--farm")
        .arg(&path)
        .args(["offers", "free"])
        .output()
        .expect("run cai farm");
    assert!(
        out_all.status.success(),
        "cai farm failed: {}",
        String::from_utf8_lossy(&out_all.stderr)
    );
    let table_text = String::from_utf8(out_all.stdout).unwrap();
    let lines: Vec<&str> = table_text.lines().collect();
    assert_eq!(lines.len(), all.len() + 1, "header + all allowance rows");

    let out_embed = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--farm")
        .arg(&path)
        .args(["offers", "free", "--kind", "embedding", "--json"])
        .output()
        .expect("run cai farm --kind embedding --json");
    assert!(
        out_embed.status.success(),
        "cai farm --kind embedding failed: {}",
        String::from_utf8_lossy(&out_embed.stderr)
    );
    let filtered: Vec<Allowance> = serde_json::from_slice(&out_embed.stdout).unwrap();
    assert!(!filtered.is_empty());
    assert!(
        filtered
            .iter()
            .all(|a| a.kinds.iter().any(|k| k == "embedding"))
    );
    assert_eq!(
        filtered.len(),
        caif::filter_by_kind(&all, Some("embedding")).len()
    );
}

#[test]
fn farm_rejects_duplicate_and_invalid_entries() {
    let dir = tempfile::tempdir().unwrap();
    let dup = dir.path().join("dup.toml");
    std::fs::write(
        &dup,
        r#"
[[allowance]]
vendor = "Acme"
url = "https://acme.example"
what = "model-a"
limits = "10 RPM"
claim = "none"
renewal = "daily"
expires = ""
trains_on_prompts = "unknown"
kinds = ["text"]
source_url = "https://example.org/list"
read_on = "2030-12-20"

[[allowance]]
vendor = "Acme"
url = "https://acme.example"
what = "model-a"
limits = "10 RPM"
claim = "none"
renewal = "daily"
expires = ""
trains_on_prompts = "unknown"
kinds = ["text"]
source_url = "https://example.org/list"
read_on = "2030-12-20"
"#,
    )
    .unwrap();
    let err = caif::load(&dup).unwrap_err();
    assert!(err.to_string().contains("duplicate"), "{err}");

    let bad_enum = dir.path().join("bad.toml");
    std::fs::write(
        &bad_enum,
        r#"
[[allowance]]
vendor = "Acme"
url = "https://acme.example"
what = "model-a"
limits = "10 RPM"
claim = "magic"
renewal = "daily"
expires = ""
trains_on_prompts = "unknown"
kinds = ["text"]
source_url = "https://example.org/list"
read_on = "2030-12-20"
"#,
    )
    .unwrap();
    let err = caif::load(&bad_enum).unwrap_err();
    assert!(err.to_string().contains("invalid claim"), "{err}");
}
