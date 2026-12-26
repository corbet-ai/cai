use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use cai::h::{HarnessCard, load_cards};

#[test]
fn repo_harness_cards_parse_and_have_unique_ids() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("h/cards");
    let cards = load_cards(&dir).expect("h/cards must parse and validate");
    assert_eq!(cards.len(), 8, "expected 8 harness cards");

    let ids: HashSet<&str> = cards.iter().map(|c| c.harness.as_str()).collect();
    assert_eq!(ids.len(), cards.len());
    for expected in [
        "agy",
        "claude",
        "claude-fla",
        "claude-free",
        "claude-go",
        "claude-remote",
        "codex",
        "opencode",
    ] {
        assert!(ids.contains(expected), "missing harness card {expected}");
    }

    for card in &cards {
        assert!(
            !card.binary.starts_with("/home/"),
            "personal path in binary: {}",
            card.binary
        );
    }
}

#[test]
fn cai_harnesses_lists_binary_model_flag_and_quota_reading() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("h/cards");
    let cards = load_cards(&dir).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--harnesses-dir")
        .arg(&dir)
        .args(["harnesses"])
        .output()
        .expect("run cai harnesses");
    assert!(
        out.status.success(),
        "cai harnesses failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), cards.len() + 1, "header + cards");
    assert!(lines[0].contains("binary"));
    assert!(lines[0].contains("model_flag"));
    assert!(lines[0].contains("quota_reading"));
    for c in &cards {
        assert!(
            stdout.contains(&c.harness)
                && stdout.contains(&c.binary)
                && stdout.contains(&c.model_flag)
                && stdout.contains(&c.quota_reading),
            "missing card fields for {} in:\n{stdout}",
            c.harness
        );
    }

    let out_json = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--harnesses-dir")
        .arg(&dir)
        .args(["harnesses", "--json"])
        .output()
        .expect("run cai harnesses --json");
    assert!(out_json.status.success());
    let parsed: Vec<HarnessCard> = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(parsed, cards);
}

#[test]
fn harness_card_rejects_mismatched_stem_and_bad_origin() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("other.toml");
    std::fs::write(
        &bad,
        r#"
harness = "demo"
binary = "demo"
version = "1.0"
headless = "demo -p"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "none"
quota_reading = "none"
notes = ""

[output]
flag = "--json"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[exit_codes]
headless_run = "unverified"

[origin]
binary = "read"
version = "read"
headless = "unverified"
model_flag = "read"
list_models = "read"
permissions_flag = "read"
environment = "unverified"
login = "read"
quota_reading = "read"
notes = "read"

[origin.output]
flag = "read"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
"#,
    )
    .unwrap();
    let err = load_cards(dir.path()).unwrap_err();
    assert!(err.to_string().contains("filename stem"), "{err}");
}
