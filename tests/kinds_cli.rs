use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use cai::m::{Catalog, KindEntry, filter_kinds_by_shape, load_kinds_vocab};

#[test]
fn repo_kinds_vocab_and_profiles_cross_validate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let vocab =
        load_kinds_vocab(&root.join("p/kinds.toml")).expect("p/kinds.toml must parse and validate");
    assert_eq!(vocab.len(), 57);
    assert_eq!(
        vocab.iter().filter(|k| k.origin == "huggingface").count(),
        47
    );
    assert_eq!(vocab.iter().filter(|k| k.origin == "ours").count(), 10);

    let vocab_ids: HashSet<&str> = vocab.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(vocab_ids.len(), vocab.len(), "kind ids must be unique");

    let cat = Catalog::load(&root.join("v"), &root.join("a"), &root.join("p"))
        .expect("repo catalog must load and cross-validate against p/kinds.toml");
    assert_eq!(cat.kinds.len(), 5);
    for kind_id in cat.kinds.keys() {
        assert!(
            vocab_ids.contains(kind_id.as_str()),
            "profile kind {kind_id:?} not in p/kinds.toml"
        );
    }
    for expected in [
        "act",
        "agentic-coding",
        "closed-set-decision",
        "code-review",
        "planning",
    ] {
        assert!(
            cat.kinds.contains_key(expected),
            "missing profile {expected}"
        );
    }
}

#[test]
fn catalog_rejects_profile_kind_missing_from_kinds_toml() {
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(p.join("kinds")).unwrap();

    std::fs::write(
        v.join("v.toml"),
        r#"
title = "V"
[[access]]
id = "a1"
path = "h"
timeout_secs = 1800
argv = ["true", "{model}"]
[[models]]
id = "m1"
maker = "mk"
access = ["a1"]
"#,
    )
    .unwrap();
    std::fs::write(
        a.join("acc.toml"),
        r#"
title = "Acc"
vendor = "v"
form = "free"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc/pool"
unmetered = true
"#,
    )
    .unwrap();
    std::fs::write(p.join("order.toml"), "account_order = [\"acc\"]\n").unwrap();
    std::fs::write(
        p.join("kinds.toml"),
        r#"
[[kind]]
id = "agentic-coding"
label = "Agentic Coding"
shape = "act"
modalities_in = ["text"]
modalities_out = ["text", "action"]
origin = "ours"
why = "Iterative multi-file coding."
"#,
    )
    .unwrap();
    std::fs::write(
        p.join("kinds/rote.toml"),
        r#"
kind = "rote"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc"
model = "m1"
"#,
    )
    .unwrap();

    let err = Catalog::load(&v, &a, &p).unwrap_err();
    assert!(
        err.to_string().contains("not declared in p/kinds.toml"),
        "{err}"
    );
}

#[test]
fn cai_kinds_lists_and_filters_by_shape() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let vocab = load_kinds_vocab(&root.join("p/kinds.toml")).unwrap();

    let out_all = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--profiles")
        .arg(root.join("p"))
        .args(["kinds"])
        .output()
        .expect("run cai kinds");
    assert!(
        out_all.status.success(),
        "cai kinds failed: {}",
        String::from_utf8_lossy(&out_all.stderr)
    );
    let table_text = String::from_utf8(out_all.stdout).unwrap();
    assert_eq!(table_text.lines().count(), vocab.len() + 1);

    let out_act = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--profiles")
        .arg(root.join("p"))
        .args(["kinds", "--shape", "act", "--json"])
        .output()
        .expect("run cai kinds --shape act --json");
    assert!(out_act.status.success());
    let filtered: Vec<KindEntry> = serde_json::from_slice(&out_act.stdout).unwrap();
    assert_eq!(
        filtered.len(),
        filter_kinds_by_shape(&vocab, Some("act")).unwrap().len()
    );
    assert!(filtered.iter().all(|k| k.shape == "act"));

    let out_bad = Command::new(env!("CARGO_BIN_EXE_cai"))
        .arg("--profiles")
        .arg(root.join("p"))
        .args(["kinds", "--shape", "bogus"])
        .output()
        .expect("run cai kinds --shape bogus");
    assert!(!out_bad.status.success());
}
