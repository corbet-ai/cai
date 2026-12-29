use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

const CAI_BIN: &str = env!("CARGO_BIN_EXE_cai");

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    v: PathBuf,
    a: PathBuf,
    p: PathBuf,
    prompting: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(observer_marker: Option<&Path>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let v = root.join("v");
        let a = root.join("a");
        let p = root.join("p");
        let prompting = p.join("prompting");
        let state = root.join("state-never-created");
        fs::create_dir_all(&v).expect("mkdir v");
        fs::create_dir_all(&a).expect("mkdir a");
        fs::create_dir_all(p.join("kinds")).expect("mkdir kinds");
        fs::create_dir_all(&prompting).expect("mkdir prompting");

        fs::write(
            v.join("example-v.toml"),
            r#"
title = "Example Vendor"

[[access]]
id = "example-cli"
path = "h"
timeout_secs = 300
argv = ["true", "{model}"]

[[access]]
id = "example-alt"
path = "h"
timeout_secs = 300
argv = ["true", "{model}"]

[[access]]
id = "example-disabled"
path = "h"
timeout_secs = 300
argv = ["true", "{model}"]

[[models]]
id = "example-driver-1"
maker = "example-maker"
access = ["example-cli", "example-alt", "example-disabled"]

[[models]]
id = "example-model-2"
maker = "example-maker"
access = ["example-cli"]

[[models]]
id = "example-model-disabled"
maker = "example-maker"
access = ["example-disabled"]

[[models]]
id = "example-model-off"
maker = "example-maker"
access = ["example-cli"]
"#,
        )
        .expect("write vendor");

        let observer_block = match observer_marker {
            Some(marker) => format!(
                r#"
[pools.observer]
kind = "command"
argv = ["touch", "{}"]
timeout_secs = 5
"#,
                marker.display()
            ),
            None => String::new(),
        };

        fs::write(
            a.join("acc-one.toml"),
            format!(
                r#"
title = "Account One"
vendor = "example-v"
form = "free"
zones = ["public"]
enabled_access = ["example-cli"]
[[pools]]
id = "acc-one/pool"
unmetered = true
{observer_block}
"#
            ),
        )
        .expect("write acc-one");

        fs::write(
            a.join("acc-two.toml"),
            r#"
title = "Account Two"
vendor = "example-v"
form = "free"
zones = ["public"]
enabled_access = ["example-cli", "example-alt"]
[[pools]]
id = "acc-two/pool"
unmetered = true
"#,
        )
        .expect("write acc-two");

        fs::write(
            a.join("acc-off.toml"),
            r#"
title = "Account Off"
vendor = "example-v"
form = "free"
zones = ["public"]
enabled_access = ["example-cli"]
[off]
since = "2026-12-01"
reason = "fixture account disabled"
[[pools]]
id = "acc-off/pool"
unmetered = true
"#,
        )
        .expect("write acc-off");

        fs::write(
            p.join("order.toml"),
            "account_order = [\"acc-one\", \"acc-two\", \"acc-off\"]\n",
        )
        .expect("write order");

        fs::write(
            p.join("kinds.toml"),
            r#"
[[kind]]
id = "text-to-image"
label = "Text-to-Image"
shape = "generate"
modalities_in = ["text"]
modalities_out = ["image"]
origin = "huggingface"

[[kind]]
id = "image-text-to-image"
label = "Image-Text-to-Image"
shape = "generate"
modalities_in = ["image", "text"]
modalities_out = ["image"]
origin = "huggingface"

[[kind]]
id = "text-to-music"
label = "Text-to-Music"
shape = "generate"
modalities_in = ["text"]
modalities_out = ["audio"]
origin = "ours"
why = "Music from words has wishes of its own, such as length, tempo and lyrics, which text-to-speech has not."
"#,
        )
        .expect("write kinds.toml");

        fs::write(
            p.join("kinds/text-to-image.toml"),
            r#"
kind = "text-to-image"
default_tier = "fast"

[[tiers]]
id = "fast"
[tiers.settings]
[[tiers.candidates]]
account = "acc-one"
model = "example-model-disabled"
access = "example-disabled"
[[tiers.candidates]]
account = "acc-one"
model = "example-model-2"
access = "example-cli"
[[tiers.candidates]]
account = "acc-one"
model = "example-driver-1"
access = "example-disabled"
[[tiers.candidates]]
account = "acc-two"
model = "example-driver-1"
access = "example-alt"

[[tiers]]
id = "strong"
[tiers.settings]
[[tiers.candidates]]
account = "acc-two"
model = "example-driver-1"
access = "example-cli"
[[tiers.candidates]]
account = "acc-off"
model = "example-model-off"
access = "example-cli"
"#,
        )
        .expect("write kind profile");

        Self {
            _dir: dir,
            root,
            v,
            a,
            p,
            prompting,
            state,
        }
    }

    fn write_sheet(&self, name: &str, body: &str) -> PathBuf {
        let path = self.prompting.join(format!("{name}.toml"));
        fs::write(&path, body).expect("write sheet");
        path
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(CAI_BIN)
            .args([
                "--vendors",
                self.v.to_str().expect("v"),
                "--accounts",
                self.a.to_str().expect("a"),
                "--profiles",
                self.p.to_str().expect("p"),
                "--state-dir",
                self.state.to_str().expect("state"),
            ])
            .args(args)
            .output()
            .expect("run cai")
    }
}

fn contains_null(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::Array(items) => items.iter().any(contains_null),
        Value::Object(map) => map.values().any(contains_null),
        _ => false,
    }
}

#[test]
fn prompting_outputs_contract_json_in_tier_order_and_deduplicates_model() {
    let fx = Fixture::new(None);
    let sheet1 = r#"schema = 1
reader = "example-image-1"
read = "2026-12-29"
kinds = ["text-to-image", "image-text-to-image"]
answers = [
    { model = "example-driver-1", access = "example-disabled" },
    { model = "example-driver-1", access = "example-alt" },
    { model = "example-driver-1", access = "example-cli" },
]
cannot = ["seed"]
[[rules]]
id = "r1"
text = "Describe the subject clearly."
source = "https://example.invalid/docs/image-1"
[limits]
prompt_chars = 1500
inputs = 2
aspects = ["1:1", "16:9"]
media_types = ["image/png"]
seconds = 10
"#;
    let p1 = fx.write_sheet("example-image-1", sheet1);
    let sheet2 = r#"schema = 1
reader = "example-model-2"
read = "2026-12-28"
kinds = ["text-to-image"]
answers = [
    { model = "example-model-2", access = "example-cli" },
]
[[rules]]
id = "r2"
text = "Keep prompts concise."
source = "https://example.invalid/docs/model-2"
"#;
    let p2 = fx.write_sheet("example-model-2", sheet2);

    let out = fx.run(&["prompting", "--kind", "text-to-image"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("pure json stdout");
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["kind"], "text-to-image");
    assert!(!contains_null(&doc));

    let sheets = doc["sheets"].as_array().expect("sheets array");
    assert_eq!(sheets.len(), 2, "example-driver-1 must appear once");

    // Candidate order: example-model-2 comes before acc-two/example-driver-1/example-alt.
    assert_eq!(sheets[0]["model"], "example-model-2");
    assert_eq!(sheets[0]["reader"], "example-model-2");
    assert_eq!(sheets[0]["offered"], true);
    assert_eq!(
        sheets[0]["revision"],
        sha256_hex(&fs::read(&p2).expect("read"))
    );
    assert_eq!(sheets[0]["read"], "2026-12-28");
    assert_eq!(sheets[0]["rules"][0]["id"], "r2");
    // Absent limits and cannot must not appear at all.
    let s0 = sheets[0].as_object().expect("obj");
    assert!(!s0.contains_key("limits"));
    assert!(!s0.contains_key("cannot"));

    assert_eq!(sheets[1]["model"], "example-driver-1");
    assert_eq!(sheets[1]["reader"], "example-image-1");
    assert_eq!(sheets[1]["offered"], true);
    assert_eq!(
        sheets[1]["revision"],
        sha256_hex(&fs::read(&p1).expect("read"))
    );
    assert_eq!(sheets[1]["limits"]["prompt_chars"], 1500);
    assert_eq!(sheets[1]["limits"]["inputs"], 2);
    assert_eq!(
        sheets[1]["limits"]["aspects"],
        serde_json::json!(["1:1", "16:9"])
    );
    assert_eq!(
        sheets[1]["limits"]["media_types"],
        serde_json::json!(["image/png"])
    );
    assert_eq!(sheets[1]["limits"]["seconds"], 10);
    assert_eq!(sheets[1]["cannot"], serde_json::json!(["seed"]));
}

#[test]
fn model_flag_accepts_offer_model_and_reader_and_shows_unoffered_sheets() {
    let fx = Fixture::new(None);
    fx.write_sheet(
        "example-image-1",
        r#"schema = 1
reader = "example-image-1"
read = "2026-12-29"
kinds = ["text-to-image"]
answers = [
    { model = "example-driver-1", access = "example-alt" },
]
"#,
    );
    fx.write_sheet(
        "example-disabled-reader",
        r#"schema = 1
reader = "example-disabled-reader"
read = "2026-12-29"
kinds = ["text-to-image"]
answers = [
    { model = "example-model-disabled", access = "example-disabled" },
]
"#,
    );
    fx.write_sheet(
        "example-off-reader",
        r#"schema = 1
reader = "example-off-reader"
read = "2026-12-29"
kinds = ["text-to-image"]
answers = [
    { model = "example-model-off", access = "example-cli" },
]
"#,
    );
    fx.write_sheet(
        "example-unoffered-only",
        r#"schema = 1
reader = "example-unoffered-only"
read = "2026-12-29"
kinds = ["text-to-image"]
answers = []
"#,
    );

    // Offered driver matched by model name and by reader name.
    for query in ["example-driver-1", "example-image-1"] {
        let out = fx.run(&["prompting", "--kind", "text-to-image", "--model", query]);
        assert!(out.status.success());
        let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
        let sheets = doc["sheets"].as_array().expect("sheets");
        assert_eq!(sheets.len(), 1, "{query}");
        assert_eq!(sheets[0]["model"], "example-driver-1");
        assert_eq!(sheets[0]["reader"], "example-image-1");
        assert_eq!(sheets[0]["offered"], true);
    }

    // Disabled offer and `off` account are absent without --model, present with offered: false with --model.
    let all: Value =
        serde_json::from_slice(&fx.run(&["prompting", "--kind", "text-to-image"]).stdout)
            .expect("json");
    assert_eq!(all["sheets"].as_array().expect("sheets").len(), 1);

    for (query, expected_model, expected_reader) in [
        (
            "example-model-disabled",
            "example-model-disabled",
            "example-disabled-reader",
        ),
        (
            // The order names the driver, also when the sheet was asked for by its reader.
            "example-disabled-reader",
            "example-model-disabled",
            "example-disabled-reader",
        ),
        (
            "example-model-off",
            "example-model-off",
            "example-off-reader",
        ),
        (
            "example-unoffered-only",
            "example-unoffered-only",
            "example-unoffered-only",
        ),
    ] {
        let out = fx.run(&["prompting", "--kind", "text-to-image", "--model", query]);
        assert!(out.status.success(), "{query}: {out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
        let sheets = doc["sheets"].as_array().expect("sheets");
        assert_eq!(sheets.len(), 1, "{query}: {doc}");
        assert_eq!(sheets[0]["model"], expected_model, "{query}");
        assert_eq!(sheets[0]["reader"], expected_reader, "{query}");
        assert_eq!(sheets[0]["offered"], false, "{query}");
    }
}

#[test]
fn known_kind_without_tier_profile_and_missing_prompting_dir_return_empty_list() {
    let fx = Fixture::new(None);
    fx.write_sheet(
        "example-music-1",
        r#"schema = 1
reader = "example-music-1"
read = "2026-12-29"
kinds = ["text-to-music"]
answers = []
"#,
    );

    let out = fx.run(&["prompting", "--kind", "text-to-music"]);
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["kind"], "text-to-music");
    assert_eq!(doc["sheets"], serde_json::json!([]));

    let out = fx.run(&[
        "prompting",
        "--kind",
        "text-to-music",
        "--model",
        "example-music-1",
    ]);
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["sheets"][0]["reader"], "example-music-1");
    assert_eq!(doc["sheets"][0]["offered"], false);

    // Override --prompting to a missing directory.
    let missing = fx.root.join("no-such-prompting");
    let out = fx.run(&[
        "--prompting",
        missing.to_str().expect("missing"),
        "prompting",
        "--kind",
        "text-to-image",
    ]);
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(doc["sheets"], serde_json::json!([]));
}

#[test]
fn unknown_kind_and_unknown_model_exit_2_with_stderr_only() {
    let fx = Fixture::new(None);
    for args in [
        &["prompting", "--kind", "not-a-kind"][..],
        &["prompting", "--kind", "text-to-image", "--model", "no-such"][..],
    ] {
        let out = fx.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).trim().is_empty(),
            "{args:?}"
        );
    }
}

#[test]
fn prompting_is_read_only_and_lenient_with_pure_json_stdout() {
    let marker = tempfile::tempdir().expect("marker dir").path().join("ran");
    let fx = Fixture::new(Some(&marker));
    fx.write_sheet(
        "example-image-1",
        r#"schema = 1
added_note = "ignored"
reader = "example-image-1"
read = "2026-12-29"
kinds = ["text-to-image"]
answers = [
    { model = "example-driver-1", access = "example-cli" },
]
[limits]
prompt_chars = 500
"#,
    );

    let out = fx.run(&["prompting", "--kind", "text-to-image"]);
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).expect("pure json on stdout");
    assert_eq!(doc["sheets"].as_array().expect("sheets").len(), 1);
    assert!(!contains_null(&doc));
    let limits = doc["sheets"][0]["limits"].as_object().expect("limits");
    assert_eq!(limits.len(), 1);
    assert_eq!(limits["prompt_chars"], 500);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("passed over"), "{err}");
    assert!(!fx.state.exists(), "must not create state dir");
    assert!(!marker.exists(), "must not run observer");
}

#[test]
fn cli_version_is_0_3_0() {
    let out = Command::new(CAI_BIN)
        .arg("--version")
        .output()
        .expect("run");
    assert!(out.status.success());
    let ver = String::from_utf8_lossy(&out.stdout);
    assert!(ver.contains("0.3.0"), "{ver}");
}
