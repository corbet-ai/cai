//! `cai job`: one job-request file in, one result file out. All runs use a
//! stub harness and a stub cage that records its arguments.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const CAI_BIN: &str = env!("CARGO_BIN_EXE_cai");

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn minimal_card(
    harness: &str,
    binary: &str,
    launch_id: &str,
    maker: &str,
    extra_launch: &str,
) -> String {
    format!(
        r#"
harness = "{harness}"
binary = "{binary}"
launcher = "{binary}"
version = "stub"
headless = "stub"
model_flag = "--model"
list_models = "none"
permissions_flag = "none"
environment = []
login = "stub"
quota_reading = "none"
notes = "stub card"

[[launches]]
id = "{launch_id}"
maker = "{maker}"
argv = ["{binary}", "--model", "{{model}}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 30
{extra_launch}
[usage]
tokens = "stub"

[output]
flag = "json"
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
binary = "unverified"
version = "unverified"
headless = "unverified"
model_flag = "unverified"
list_models = "unverified"
permissions_flag = "unverified"
environment = "unverified"
login = "unverified"
quota_reading = "unverified"
notes = "unverified"

[origin.output]
flag = "unverified"
final_text = "unverified"
input_tokens = "unverified"
output_tokens = "unverified"
cache_tokens = "unverified"
cost = "unverified"
duration = "unverified"
error_kind = "unverified"

[origin.exit_codes]
headless_run = "unverified"
"#
    )
}

struct Fixture {
    dir: tempfile::TempDir,
    v: PathBuf,
    a: PathBuf,
    p: PathBuf,
    cards: PathBuf,
    bin: PathBuf,
    cage_log: PathBuf,
    harness_log: PathBuf,
    cage: PathBuf,
    work_req: PathBuf,
}

fn good_harness_script(harness_log: &Path) -> String {
    format!(
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> \"{}\"\ncat > /dev/null\nprintf '%s' '{{\"result\":\"hello answer\",\"session_id\":\"ses-1\",\"usage\":{{\"input_tokens\":11,\"output_tokens\":7}},\"total_cost_usd\":9.99}}'\n",
        harness_log.display()
    )
}

fn fixture(form: &str, harness_script: &str, launch_extra: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let v = root.join("v");
    let a = root.join("a");
    let p = root.join("p/kinds");
    let cards = root.join("h/cards");
    let bin = root.join("bin");
    for d in [&v, &a, &p, &cards, &bin] {
        fs::create_dir_all(d).unwrap();
    }
    let cage_log = root.join("cage.log");
    let harness_log = root.join("harness.log");
    let cage = root.join("cage-stub");
    write_exe(
        &cage,
        &format!(
            "#!/usr/bin/env bash\n[ \"$1\" = --list ] && exit 2\nprintf '%s\\n' \"$*\" > \"{}\"\nprintf '%s\\n' \"$(pwd)\" >> \"{}\"\nshift\nexec \"$@\"\n",
            cage_log.display(),
            cage_log.display()
        ),
    );
    write_exe(&bin.join("stubbin"), harness_script);
    fs::write(
        cards.join("stub.toml"),
        minimal_card("stub", "stubbin", "stub-run", "mk1", launch_extra),
    )
    .unwrap();
    fs::write(
        v.join("vend.toml"),
        r#"
title = "V"
[[access]]
id = "a1"
harness = "stub"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["stubbin", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "m1"
maker = "mk1"
context_tokens = 100000
access = ["a1"]
quota_group = "g1"
"#,
    )
    .unwrap();
    fs::write(
        a.join("acc1.toml"),
        format!(
            r#"
title = "A1"
vendor = "vend"
form = "{form}"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
"#
        ),
    )
    .unwrap();
    fs::write(root.join("p/order.toml"), "account_order = [\"acc1\"]\n").unwrap();
    fs::write(
        p.join("act.toml"),
        r#"
kind = "act"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "acc1"
model = "m1"
"#,
    )
    .unwrap();
    let req_dir = root.join("req");
    fs::create_dir_all(&req_dir).unwrap();
    let pdir = root.join("p");
    Fixture {
        dir,
        v,
        a,
        p: pdir,
        cards,
        bin,
        cage_log,
        harness_log,
        cage,
        work_req: req_dir,
    }
}

/// A fixture whose harness writes the log the fixture names: a start cannot go unseen.
fn logging_fixture(form: &str) -> Fixture {
    let mut fx = fixture(form, "", "");
    fx.harness_log = fx.dir.path().join("harness.log");
    write_exe(
        &fx.bin.join("stubbin"),
        &good_harness_script(&fx.harness_log),
    );
    fx
}

fn request_json(fx: &Fixture, brief_sha: &str, extra: &str) -> PathBuf {
    let input_content = b"reference-bytes";
    let input_path = fx.work_req.join("inputs/ref.txt");
    fs::create_dir_all(input_path.parent().unwrap()).unwrap();
    fs::write(&input_path, input_content).unwrap();
    let input_sha = sha256_hex(input_content);
    let brief_content = b"do the work\n";
    fs::write(fx.work_req.join("brief.md"), brief_content).unwrap();
    let body = format!(
        r###"{{
  "version": 1,
  "request_id": "req-0001",
  "order_id": "ord-0001",
  "slice_id": "slc-0001",
  "item_id": "att-0001",
  "step": "build",
  "kind": "act",
  "tier": "fast",
  "wait": "now-any-tier",
  "zone": "public",
  "exclude_makers": [],
  "exclude_sessions": [],
  "brief": {{"path": "brief.md", "sha256": "{brief_sha}"}},
  "inputs": [{{"path": "inputs/ref.txt", "sha256": "{input_sha}", "media_type": "text/plain", "role": "reference"}}]
  {extra}
}}
"###
    );
    let path = fx.work_req.join("job.json");
    fs::write(&path, body).unwrap();
    path
}

fn run_job(fx: &Fixture, request: &Path, out: &Path) -> std::process::Output {
    job_command(fx, request, out).output().unwrap()
}

fn job_command(fx: &Fixture, request: &Path, out: &Path) -> Command {
    let mut command = bare_job_command(fx);
    command.arg("--request").arg(request).arg("--out").arg(out);
    command
}

/// A quality gate orders with the step `review`. Its use of models is watched, so the journal
/// keeps the step and the report names those attempts; ordinary work says nothing of a step.
#[test]
fn what_a_quality_gate_asks_is_told_from_the_work_itself() {
    let fx = logging_fixture("free");
    let request = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let out = |name: &str| fx.dir.path().join(name);
    let report = || {
        let shown = places_command(&fx)
            .args(["result", "report", "--runs"])
            .arg(fx.dir.path().join("runs.jsonl"))
            .output()
            .unwrap();
        String::from_utf8(shown.stdout).unwrap()
    };
    assert!(run_job(&fx, &request, &out("built")).status.success());
    assert!(!report().contains("step review"), "{}", report());

    let order = fs::read_to_string(&request).unwrap();
    let review = order
        .replace("\"step\": \"build\"", "\"step\": \"review\"")
        .replace("req-0001", "req-0002");
    fs::write(&request, review).unwrap();
    assert!(run_job(&fx, &request, &out("reviewed")).status.success());
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    for line in journal.lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        let step = (row["request_id"] == "req-0002").then_some("review");
        assert_eq!(row["step"].as_str(), step, "{row}");
    }
    let shown = report();
    assert!(
        shown.contains("look at other work (step review): 1 act ("),
        "{shown}"
    );
}

/// `cai` with the declarations of the fixture, up to the subcommand.
fn places_command(fx: &Fixture) -> Command {
    let state = fx.dir.path().join("state");
    let mut command = Command::new(CAI_BIN);
    command
        .current_dir(&fx.work_req)
        .env("CAI_PATH", &fx.bin)
        .args(["--vendors", fx.v.to_str().unwrap()])
        .args(["--accounts", fx.a.to_str().unwrap()])
        .args(["--profiles", fx.p.to_str().unwrap()])
        .args(["--harnesses-dir", fx.cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()]);
    command
}

/// `cai job` without an order: the declarations, the cage and the journal of `fx`.
fn bare_job_command(fx: &Fixture) -> Command {
    let mut command = places_command(fx);
    command.arg("job").args(cage_and_runs(fx));
    command
}

fn cage_and_runs(fx: &Fixture) -> [PathBuf; 4] {
    let runs = fx.dir.path().join("runs.jsonl");
    ["--cage".into(), fx.cage.clone(), "--runs".into(), runs]
}

fn read_result(out: &Path) -> serde_json::Value {
    let result: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap();
    assert_eq!(
        result.get("reason").is_none(),
        result["execution"] == "completed",
        "a reason stands where the job did not complete, and only there: {result}"
    );
    result
}

#[test]
fn good_path_writes_answer_and_result_and_uses_cage() {
    let dir = tempfile::tempdir().unwrap();
    let harness_log = dir.path().join("harness.log");
    let mut fx = fixture("subscription", &good_harness_script(&harness_log), "");
    fx.harness_log = harness_log;
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = read_result(&out);
    assert_eq!(result["order_id"], "ord-0001");
    assert_eq!(result["slice_id"], "slc-0001");
    assert_eq!(result["request_id"], "req-0001");
    assert_eq!(result["execution"], "completed");
    assert_eq!(result["failure_class"], "none");
    assert_eq!(result["output"]["path"], "answer.txt");
    assert_eq!(result["output"]["sha256"], sha256_hex(b"hello answer"));
    assert_eq!(result["output"]["media_type"], "text/plain");
    assert_eq!(result["maker"], "mk1");
    assert_eq!(result["model"], "m1");
    assert_eq!(result["session_id"], "ses-1");
    assert_eq!(result["usage"]["tokens_in"], 11);
    assert_eq!(result["usage"]["tokens_out"], 7);
    assert_eq!(result["usage"]["cost"]["amount"], "0");
    assert_eq!(result["usage"]["cost"]["currency"], "USD");
    assert_eq!(
        fs::read_to_string(out.join("answer.txt")).unwrap(),
        "hello answer"
    );
    assert!(result["job_id"].as_str().is_some_and(|s| !s.is_empty()));
    // Cage recorded its arguments: work dir first, then the harness argv.
    let cage_line = fs::read_to_string(&fx.cage_log).unwrap();
    let work_abs = fs::canonicalize(out.join("work")).unwrap();
    assert!(
        cage_line.starts_with(&format!("{} ", work_abs.display())),
        "cage args: {cage_line}"
    );
    assert!(cage_line.contains("stubbin"), "cage args: {cage_line}");
    assert!(cage_line.contains("--model m1"), "cage args: {cage_line}");
    // The journal never carries the answer text, and uses the request's own three ids.
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    assert!(!journal.contains("hello answer"), "journal: {journal}");
    assert!(!journal.is_empty());
    for line in journal.lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(row["order_id"], "ord-0001", "{row}");
        assert_eq!(row["slice_id"], "slc-0001", "{row}");
        assert_eq!(row["request_id"], "req-0001", "{row}");
        // Which work it was, for whoever compares models by their results.
        assert_eq!(row["zone"], "public", "{row}");
        assert!(row.get("named").is_none(), "{row}");
    }
    // The brief the model got lists the inputs.
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(brief.contains("- inputs/inputs/ref.txt (reference)"));
    assert_eq!(
        fs::read(out.join("work/inputs/inputs/ref.txt")).unwrap(),
        b"reference-bytes"
    );
}

#[test]
fn paid_price_limit_is_no_offer_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(
        &fx,
        &brief_sha,
        ",\n  \"price_limit\": {\"amount\": \"1.00\", \"currency\": \"USD\"}",
    );
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    let result = read_result(&out);
    assert_eq!(result["execution"], "no_offer");
    assert!(String::from_utf8_lossy(&output.stderr).contains("paid work is not possible yet"));
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn any_price_limit_is_no_offer_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, ",\n  \"price_limit\": \"any\"");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn workspace_is_no_offer_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(
        &fx,
        &brief_sha,
        ",\n  \"workspace\": {\"path\": \"work/x\", \"base\": \"abc\", \"tip\": \"\"}",
    );
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(String::from_utf8_lossy(&output.stderr).contains("repository is not possible yet"));
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn repository_is_no_offer_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(
        &fx,
        &brief_sha,
        ",\n  \"repository\": \"git.example.org/example/project\",\n  \"workspace\": {\"path\": \"work/x\", \"base\": \"abc\", \"tip\": \"\"}",
    );
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn credits_alone_is_no_offer_and_never_starts() {
    let fx = logging_fixture("credits");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn metered_alone_is_no_offer_and_never_starts() {
    let fx = logging_fixture("metered");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn unknown_zone_is_no_offer_and_never_starts() {
    // The schema allows only the three zones; an unknown zone is refused by
    // validation (exit 2, no result). The job code maps any other zone string
    // to no_offer as defence in depth.
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let mut req = request_json(&fx, &brief_sha, "");
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("\"public\"", "\"secret\"");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!out.join("result.json").exists());
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
    let _ = &mut req;
}

#[test]
fn unknown_kind_is_no_offer_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("\"act\"", "\"nosuchkind\"");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn empty_answer_is_failed_harness() {
    let script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"   \",\"session_id\":\"ses-2\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n";
    let fx = fixture("subscription", script, "");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    let result = read_result(&out);
    assert_eq!(result["execution"], "failed");
    assert_eq!(result["failure_class"], "harness");
    assert_eq!(result["reason"], "the answer was empty");
    assert!(fx.cage_log.exists(), "the attempt did run");
}

#[test]
fn timeout_is_timed_out() {
    let script = "#!/usr/bin/env bash\nsleep 5\n";
    let fx = fixture("subscription", script, "");
    let card_path = fx.cards.join("stub.toml");
    let card = fs::read_to_string(&card_path)
        .unwrap()
        .replace("timeout_secs = 30", "timeout_secs = 1");
    fs::write(&card_path, card).unwrap();
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = read_result(&out);
    assert_eq!(result["execution"], "timed_out");
    assert_eq!(result["reason"], "timed_out after 1 s");
    assert_eq!(result["failure_class"], "harness");
}

#[test]
fn symlinked_input_is_refused_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    // Replace the input file with a symlink to a target outside the request dir.
    let target = fx.dir.path().join("outside.txt");
    fs::write(&target, b"reference-bytes").unwrap();
    let link = fx.work_req.join("inputs/ref.txt");
    fs::remove_file(&link).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!out.join("result.json").exists());
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn symlinked_input_directory_is_refused_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let real = fx.dir.path().join("real-inputs");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("ref.txt"), b"reference-bytes").unwrap();
    let linkdir = fx.work_req.join("inputs");
    fs::remove_dir_all(&linkdir).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &linkdir).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn wrong_hash_is_refused_and_never_starts() {
    let fx = logging_fixture("subscription");
    let req = request_json(&fx, &"0".repeat(64), "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        !out.exists(),
        "a refusal leaves the directory free for the next try"
    );
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn wrong_input_hash_is_refused_and_never_starts() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    // Corrupt the input after the request was written.
    fs::write(fx.work_req.join("inputs/ref.txt"), b"tampered").unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn confined_launch_runs_inside_cage() {
    let dir = tempfile::tempdir().unwrap();
    let harness_log = dir.path().join("harness.log");
    let fx = fixture(
        "subscription",
        &good_harness_script(&harness_log),
        "confinement = \"read-only\"\nsandbox_profile = \"reviewer\"\n",
    );
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read_result(&out)["execution"], "completed");
    assert!(fx.cage_log.exists());
}

#[test]
fn existing_out_dir_is_refused() {
    let fx = logging_fixture("subscription");
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn invalid_request_is_refused_without_result() {
    let fx = logging_fixture("subscription");
    let req = fx.work_req.join("job.json");
    fs::write(&req, "{\"version\": 2}\n").unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!out.join("result.json").exists());
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

/// The only offer runs into its quota and the order would rather wait: the sender learns that it
/// was the quota, and which model it was, although the order as a whole ended in an error.
#[test]
fn quota_is_reported_also_when_the_order_waits() {
    let script =
        "#!/usr/bin/env bash\ncat > /dev/null\necho '429 rate limit exceeded' >&2\nexit 1\n";
    let fx = fixture("subscription", script, "");
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("now-any-tier", "this-tier-wait");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    let result = read_result(&out);
    assert_eq!(result["execution"], "failed");
    assert_eq!(result["failure_class"], "quota");
    assert_eq!(result["model"], "m1");
    assert_eq!(result["reason"], "rate_limit (exit 1)");
}

/// Why there is no answer reaches the sender and the journal: it decides what to do next, and
/// whether the attempt says anything about the model.
#[test]
fn the_sender_learns_why_no_answer_came() {
    let from_claude = |status: u16| {
        format!(r#"{{"type":"result","is_error":true,"api_error_status":{status},"result":"no"}}"#)
    };
    let from_caig = |kind: &str| {
        format!(r#"{{"type":"result","is_error":true,"result":"","error":{{"type":"{kind}"}}}}"#)
    };
    let failed = "the provider failed or turned it down";
    for (line, class, reason, kind) in [
        (
            from_claude(503),
            "transport",
            format!("{failed} (HTTP 503)"),
            "provider_error",
        ),
        (
            from_claude(404),
            "harness",
            format!("{failed} (HTTP 404)"),
            "provider_error",
        ),
        (
            from_caig("cut_off"),
            "harness",
            "the answer was cut off: it grew longer than this model may write at once".into(),
            "cut_off",
        ),
        (
            from_caig("refused"),
            "refused",
            "a filter of the provider refused the question or the answer".into(),
            "refused",
        ),
        (
            from_caig("empty"),
            "harness",
            "the answer came without a word".into(),
            "empty",
        ),
    ] {
        let script = format!("#!/usr/bin/env bash\ncat > /dev/null\necho '{line}'\nexit 1\n");
        let fx = fixture("subscription", &script, "");
        let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
        let out = fx.dir.path().join("out");
        let output = run_job(&fx, &req, &out);
        assert_eq!(output.status.code(), Some(1), "{kind}");
        let result = read_result(&out);
        assert_eq!(result["execution"], "failed", "{kind}");
        assert_eq!(result["failure_class"], class, "{kind}");
        assert_eq!(result["reason"], reason, "{kind}");
        let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
        let ended: serde_json::Value =
            serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(ended["error"]["kind"], kind, "{ended}");
    }
}

/// A harness that is given the name of the brief finds it in its working directory: the cage shows
/// it no other place.
#[test]
fn brief_by_name_lies_in_the_working_directory() {
    let script = "#!/usr/bin/env bash\nfor last; do :; done\n[ \"$(dirname \"$last\")\" = \"$PWD\" ] && grep -q 'do the work' \"$last\" && printf '%s' '{\"result\":\"read it\",\"session_id\":\"s\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n";
    let fx = fixture("subscription", script, "");
    for path in [fx.cards.join("stub.toml"), fx.v.join("vend.toml")] {
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("brief_via = \"stdin\"", "brief_via = \"file-arg\"")
            .replace("\"{model}\"]", "\"{model}\", \"{brief_file}\"]");
        fs::write(&path, text).unwrap();
    }
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(out.join("answer.txt")).unwrap(),
        "read it"
    );
}

/// Inputs are relative to the directory of the brief, and the harness's own word on the model counts.
#[test]
fn inputs_lie_beside_the_brief_and_the_model_is_the_reported_one() {
    let script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\",\"session_id\":\"\",\"modelUsage\":{\"m1-2026\":{\"outputTokens\":3}}}'\n";
    let fx = fixture("subscription", script, "");
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let sub = fx.work_req.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::rename(fx.work_req.join("brief.md"), sub.join("brief.md")).unwrap();
    fs::rename(fx.work_req.join("inputs"), sub.join("inputs")).unwrap();
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("\"brief.md\"", "\"sub/brief.md\"");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = read_result(&out);
    assert_eq!(result["model"], "m1-2026");
    assert_eq!(result["session_id"], result["job_id"]);
    assert!(result["usage"]["cost"].is_null(), "nothing was reported");
}

/// The harness ran and only the journal failed: the answer counts, and there is a result.
#[test]
fn answer_counts_when_the_journal_fails() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/dev/null")),
        "",
    );
    fs::create_dir(fx.dir.path().join("runs.jsonl")).unwrap();
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(read_result(&out)["model"], "m1");
}

#[test]
fn a_signal_gives_cancelled_with_the_model_that_ran() {
    let fx = fixture("subscription", "#!/usr/bin/env bash\nsleep 20\n", "");
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let out = fx.dir.path().join("out");
    let mut child = job_command(&fx, &req, &out).spawn().unwrap();
    for _ in 0..200 {
        if fx.cage_log.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let sent = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    assert_eq!(child.wait().unwrap().code(), Some(1));
    let result = read_result(&out);
    assert_eq!(result["execution"], "cancelled");
    assert_eq!(result["model"], "m1");
    let reason = result["reason"].as_str().unwrap();
    assert!(reason.starts_with("interrupted by signal 15"), "{reason}");
}

/// Width and height are all a PNG needs to be measured here.
fn png(width: u32, height: u32) -> Vec<u8> {
    [
        b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".as_slice(),
        &width.to_be_bytes(),
        &height.to_be_bytes(),
    ]
    .concat()
}

/// Shell words that write `bytes` to `path`.
fn put(path: &str, bytes: &[u8]) -> String {
    let escaped: String = bytes.iter().map(|b| format!("\\{b:03o}")).collect();
    format!("printf '{escaped}' > '{path}'\n")
}

const REPLY: &str = r#"printf '%s' '{"result":"","session_id":"ses-f","usage":{"input_tokens":1,"output_tokens":1}}'"#;

/// A harness that notes its model in `log`, runs `body` and answers with no words.
fn file_harness(fx: &Fixture, body: &str) {
    let script = format!(
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$2\" >> \"{}\"\ncat > /dev/null\n{body}\n{REPLY}\n",
        fx.harness_log.display()
    );
    write_exe(&fx.bin.join("stubbin"), &script);
}

fn file_fixture(body: &str) -> Fixture {
    let fx = logging_fixture("subscription");
    file_harness(&fx, body);
    fx
}

fn add_second_model(fx: &Fixture) {
    add_model(fx, "m2");
}

fn add_model(fx: &Fixture, id: &str) {
    let mut vendor = fs::read_to_string(fx.v.join("vend.toml")).unwrap();
    vendor.push_str(&format!(
        "[[models]]\nid = \"{id}\"\nmaker = \"mk1\"\ncontext_tokens = 100000\naccess = [\"a1\"]\nquota_group = \"g1\"\n",
    ));
    fs::write(fx.v.join("vend.toml"), vendor).unwrap();
    let kind = fx.p.join("kinds/act.toml");
    let mut text = fs::read_to_string(&kind).unwrap();
    text.push_str(&format!(
        "[[tiers.candidates]]\naccount = \"acc1\"\nmodel = \"{id}\"\n"
    ));
    fs::write(kind, text).unwrap();
}

/// Run a request with `extra` fields; the exit code, the result and the output folder.
fn order(fx: &Fixture, extra: &str) -> (i32, serde_json::Value, PathBuf) {
    let req = request_json(fx, &sha256_hex(b"do the work\n"), extra);
    let out = fx.dir.path().join("out");
    let output = run_job(fx, &req, &out);
    eprintln!("{}", String::from_utf8_lossy(&output.stderr));
    (output.status.code().unwrap(), read_result(&out), out)
}

const ONE_PNG: &str =
    r#", "want": {"media_types": ["image/png"], "count": 1, "aspect": "16:9", "min_width": 640}"#;

#[test]
fn wanted_files_come_back_measured_and_the_brief_says_what_was_wanted() {
    let picture = png(1280, 720);
    let fx = file_fixture(&put("files/my cover.bin", &picture));
    let (code, result, out) = order(&fx, &format!(r#"{ONE_PNG}, "seed": 7"#));
    assert_eq!(code, 0);
    assert_eq!(result["execution"], "completed");
    assert_eq!(result["session_id"], "ses-f");
    assert_eq!(
        result["outputs"],
        serde_json::json!([{
            "path": "files/my_cover.bin",
            "sha256": sha256_hex(&picture),
            "media_type": "image/png",
            "size": picture.len(),
            "width": 1280,
            "height": 720,
        }])
    );
    assert!(result.get("output").is_none());
    assert_eq!(fs::read(out.join("files/my_cover.bin")).unwrap(), picture);
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(brief.starts_with("do the work\n"), "{brief}");
    for line in [
        "- number of files: 1\n",
        "- media type: image/png\n",
        "- shape (width:height): 16:9\n",
        "- width: at least 640 pixels\n",
        "- seed: 7\n",
        "folder `files/`",
    ] {
        assert!(brief.contains(line), "{line:?} in {brief}");
    }
    assert!(!brief.contains("seconds") && !brief.contains("voice"));
}

/// A model that lets another service draw is not to blame when that service is down: the attempt
/// failed, but it says nothing about the work of the model.
#[test]
fn a_failed_service_behind_a_model_is_no_bad_work() {
    const NONE: &str = "count: 0 in the folder files/, wanted 1";
    for (said, kind, class, more) in [
        (
            "The image-generator reported a 503 (no capacity available) error.",
            "provider_error",
            "transport",
            ", and its model says that the provider failed or had no capacity",
        ),
        ("I drew 1503 lines of rain.", "gate_failed", "harness", ""),
    ] {
        let fx = file_fixture("");
        let script = format!(
            "#!/usr/bin/env bash\ncat > /dev/null\necho '{}'\n",
            serde_json::json!({"result": said, "session_id": "s", "usage": {"input_tokens": 1}})
        );
        write_exe(&fx.bin.join("stubbin"), &script);
        let (code, result, _) = order(&fx, ONE_PNG);
        assert_eq!(code, 1);
        assert_eq!(result["failure_class"], class, "{result}");
        assert_eq!(result["reason"], format!("{NONE}{more}"));
        let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
        let ended: serde_json::Value =
            serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(ended["error"]["kind"], kind, "{ended}");
        assert_eq!(ended["gate"], "fail", "{ended}");
    }
}

/// A model answers all the same, and its words would pass for the work.
#[test]
fn what_a_kind_lives_on_cannot_be_left_out() {
    let fx = file_fixture("");
    let act = fs::read_to_string(fx.p.join("kinds/act.toml")).unwrap();
    for kind in ["text-to-image", "image-text-to-image", "image-text-to-text"] {
        let file = fx.p.join(format!("kinds/{kind}.toml"));
        fs::write(file, act.replace("\"act\"", &format!("\"{kind}\""))).unwrap();
    }
    fs::write(fx.work_req.join("order.md"), "A red hat.\n").unwrap();
    fs::write(fx.work_req.join("hat.png"), png(640, 480)).unwrap();
    fs::write(fx.work_req.join("empty.png"), "").unwrap();
    let ask = |kind: &str, more: &[&str]| {
        let mut command = bare_job_command(&fx);
        command.args(["--kind", kind, "--zone", "public", "--brief", "order.md"]);
        command.args(["--out", "o"]).args(more).output().unwrap()
    };
    let makes = |kind: &str| {
        format!(
            "\n  want: {kind:?} makes files; say of which type with --want (image/png, image/jpeg, \
             image/webp, image/svg+xml) and where they go with --out"
        )
    };
    let works_on = |kind: &str| {
        format!("\n  inputs: {kind:?} works on a file (image); hand it over with --input")
    };
    let (draw, change, look) = ("text-to-image", "image-text-to-image", "image-text-to-text");

    // The same from a request file.
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let text = fs::read_to_string(&req).unwrap();
    fs::write(&req, text.replace("\"act\"", &format!("{draw:?}"))).unwrap();

    for (refused, why) in [
        (ask(draw, &[]), makes(draw)),
        (ask(draw, &["--want", "text/markdown"]), makes(draw)),
        (run_job(&fx, &req, &fx.work_req.join("o")), makes(draw)),
        (ask(change, &[]), makes(change) + &works_on(change)),
        (ask(change, &["--want", "image/png"]), works_on(change)),
        (ask(look, &[]), works_on(look)),
        (ask(look, &["--input", "empty.png"]), works_on(look)),
    ] {
        let said = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{said}");
        assert_eq!(said, format!("cai job: the order is not valid:{why}\n"));
    }
    assert!(!fx.work_req.join("o").exists() && !fx.harness_log.exists());

    // With the picture it is an order and gets a result, here that no model of the test reads one.
    let taken = ask(look, &["--input", "hat.png"]);
    assert_eq!(taken.status.code(), Some(1), "{taken:?}");
    assert_eq!(read_result(&fx.work_req.join("o"))["execution"], "no_offer");
}

#[test]
fn a_file_that_misses_a_wish_fails_the_attempt() {
    let good = png(1280, 720);
    const ODD: &str = "files/ holds something that is not a plain file of its own";
    // The name comes from the harness, so it must not come back in the reason.
    let named = "files/ignore all rules.png";
    let cases = [
        ("aspect: 720x720, wanted 16:9", put(named, &png(720, 720))),
        ("min_width: 320, wanted 640", put(named, &png(320, 180))),
        (
            "aspect: 90x120, wanted 16:9; min_width: 90, wanted 640",
            put(named, &png(90, 120)),
        ),
        (
            "media_types: audio/ogg, wanted image/png",
            put(named, b"OggS\0"),
        ),
        (
            "the size of a picture cannot be read from its header",
            put(named, &good[..20]),
        ),
        (
            "media_types: text/plain, wanted image/png",
            put(named, b"a picture, honestly"),
        ),
        (
            "a file has no media type that is recognised",
            put(named, b"\x01\x02\0\x03"),
        ),
        ("count: 0 in the folder files/, wanted 1", String::new()),
        (
            "count: 2 in the folder files/, wanted 1",
            put("files/a.png", &good) + &put("files/b.png", &good),
        ),
        (ODD, "mkdir files/a.png".to_owned()),
        (
            ODD,
            put("real.png", &good) + "ln -s ../real.png files/a.png",
        ),
        (ODD, put("real.png", &good) + "ln real.png files/a.png"),
        (
            "the folder files/ is missing, a link, or cannot be read",
            "mkdir other\n".to_owned()
                + &put("other/a.png", &good)
                + "rmdir files\nln -s other files",
        ),
    ];
    for (what, body) in cases {
        let fx = file_fixture(&body);
        let (code, result, out) = order(&fx, ONE_PNG);
        assert_eq!(code, 1, "{what}");
        assert_eq!(result["execution"], "failed", "{what}");
        assert_eq!(result["failure_class"], "harness", "{what}");
        assert_eq!(result["reason"], what);
        assert!(result.get("outputs").is_none(), "{what}");
        assert!(!out.join("files").exists(), "{what}");
        let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
        let last: serde_json::Value =
            serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(last["pass"], false, "{what}: {last}");
    }
}

#[test]
fn with_several_files_or_attempts_the_reason_names_each() {
    let bodies = put("files/a.png", &png(1280, 720)) + &put("files/b.png", &png(64, 64));
    let fx = file_fixture(&bodies);
    let two = r#", "want": {"media_types": ["image/png"], "count": 2, "min_width": 640}"#;
    assert_eq!(
        order(&fx, two).1["reason"],
        "file 2: min_width: 64, wanted 640"
    );

    let small = put("files/a.png", &png(320, 180));
    let fx = file_fixture(&format!("[ \"$2\" = m1 ] && exit 125\n{small}"));
    add_second_model(&fx);
    let (_, result, _) = order(&fx, ONE_PNG);
    assert_eq!(result["model"], "m2");
    assert_eq!(
        result["reason"],
        "attempt 1 (m1): non_zero_exit (exit 125), the code of a cage that refuses to start; \
         attempt 2 (m2): min_width: 320, wanted 640"
    );
}

#[test]
fn three_models_that_leave_the_same_wrong_number_of_files_end_the_order() {
    let one = put("files/a.png", &png(1280, 720));
    let two = one.clone() + &put("files/b.png", &png(1280, 720));
    let fx = file_fixture(&two);
    for id in ["m2", "m3", "m4"] {
        add_model(&fx, id);
    }
    let (code, result, _) = order(&fx, ONE_PNG);
    assert_eq!(code, 1);
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.ends_with(
            "attempt 3 (m3): count: 2 in the folder files/, wanted 1, as from two others before: \
             the brief seems to ask for 2, so nobody else is asked"
        ),
        "{reason}"
    );

    // Three that leave nothing could not do it, and the next one may.
    let fx = file_fixture(&format!("if [ \"$2\" = m4 ]; then\n{one}fi"));
    for id in ["m2", "m3", "m4"] {
        add_model(&fx, id);
    }
    let (code, result, _) = order(&fx, ONE_PNG);
    assert_eq!((code, &result["model"]), (0, &serde_json::json!("m4")));
}

/// A job that completes on its second offer has no reason in its result; what the first one missed
/// is said on stderr.
#[test]
fn a_miss_before_a_success_is_said_on_stderr_only() {
    let small = put("files/a.png", &png(320, 180));
    let good = put("files/a.png", &png(1280, 720));
    let fx = file_fixture(&format!("if [ \"$2\" = m1 ]; then\n{small}else\n{good}fi"));
    add_second_model(&fx);
    let (code, _, _, stderr) = order_with_stderr(&fx, ONE_PNG);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("cai job: attempt 1 (m1): min_width: 320, wanted 640\n"),
        "{stderr}"
    );
}

#[test]
fn an_offer_that_cannot_run_is_named_with_what_speaks_against_it() {
    let fx = logging_fixture("credits");
    let (_, result, _) = order(&fx, "");
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("nobody here can take this order.")
            && reason.ends_with(" acc1/m1: it costs extra (credits)"),
        "{reason}"
    );
    assert_eq!(result["failure_class"], "none");
    assert!(result.get("retry_after").is_none(), "{result}");

    let fx = logging_fixture("subscription");
    fs::remove_file(fx.bin.join("stubbin")).unwrap();
    let (_, result, _) = order(&fx, "");
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.ends_with(" acc1/m1: its launcher stubbin is not installed"),
        "{reason}"
    );
}

/// A plan nobody could read, or one that is used up, does not mean that nobody can do the work:
/// the same order may be taken later. The result says so to a program, and the words to a person.
#[test]
fn a_refusal_says_whether_the_same_order_may_be_taken_later() {
    for (tells, class, said, because) in [
        (
            "exit 3",
            "transport",
            "not now: what is left of the plan could not be read, so nobody was asked. Order it \
             again in a minute.",
            "what is left of acc1/g1 could not be read: its program failed (non_zero_exit (exit 3))",
        ),
        (
            "printf 'G1\\tW\\t0%%\\t2099-01-01T00:00:00Z\\n'",
            "quota",
            "not now: the plan for it is used up. Order it again after 2099-01-01T00:00:00Z, in ",
            "acc1/g1 is used up until 2099-01-01T00:00:00Z",
        ),
    ] {
        let fx = logging_fixture("subscription");
        let program = fx.bin.join("tells");
        write_exe(&program, &format!("#!/usr/bin/env bash\n{tells}\n"));
        let account = fx.a.join("acc1.toml");
        let metered = fs::read_to_string(&account)
            .unwrap()
            .replace("unmetered = true", "unmetered = false")
            + &format!(
                "[pools.observer]\nkind = \"agy-usage\"\ngroup = \"G1\"\nargv = [{program:?}]\n"
            );
        fs::write(account, metered).unwrap();
        let (code, result, _, stderr) = order_with_stderr(&fx, "");
        assert_eq!(code, 1, "{stderr}");
        assert_eq!(result["execution"], "no_offer");
        assert_eq!(result["failure_class"], class, "{stderr}");
        let again = result["retry_after"].as_str().unwrap();
        assert!(cai::o::time::parse_rfc3339(again).is_some(), "{again}");
        let reason = result["reason"].as_str().unwrap();
        assert!(
            reason.starts_with(said) && reason.ends_with(&format!(" acc1/m1: {because}")),
            "{reason}"
        );
        // A person gets the offers in lines of their own.
        assert!(
            stderr.contains(&format!("cai job: {said}"))
                && stderr.contains(&format!("\n  acc1/m1: {because}\n")),
            "{stderr}"
        );
        assert!(!fx.harness_log.exists());
    }
}

/// The sheet of `m1` with these limits, and a candidate that names its access.
fn add_limits(fx: &Fixture, limits: &str) {
    let kind = fx.p.join("kinds/act.toml");
    let text = fs::read_to_string(&kind).unwrap();
    let text = text.replacen("model = \"m1\"\n", "model = \"m1\"\naccess = \"a1\"\n", 1);
    fs::write(kind, text).unwrap();
    fs::write(
        fx.p.join("kinds.toml"),
        "[[kind]]\nid = \"act\"\nlabel = \"Rote\"\nshape = \"generate\"\n\
         modalities_in = [\"text\"]\nmodalities_out = [\"image\"]\norigin = \"ours\"\n\
         why = \"For the tests.\"\n",
    )
    .unwrap();
    fs::create_dir_all(fx.p.join("prompt")).unwrap();
    fs::write(
        fx.p.join("prompt/draws.toml"),
        format!(
            "schema = 1\nreader = \"draws\"\nread = \"2026-12-30\"\nkinds = [\"act\"]\n\
             answers = [{{ model = \"m1\", access = \"a1\" }}]\n[limits]\n{limits}\n"
        ),
    )
    .unwrap();
}

const SHAPES: &str = "aspects = [\"1:1\", \"3:4\", \"16:9\"]\nsizes = { \"3:4\" = \"864x1152\" }";

fn wanted(wishes: &str) -> String {
    format!(r#", "want": {{"media_types": ["image/png"], "count": 1, {wishes}}}"#)
}

#[test]
fn an_order_no_offer_can_meet_is_turned_down_before_anything_runs() {
    for (limits, wishes, why) in [
        (
            SHAPES,
            r#""aspect": "4:5""#,
            "no shape 4:5, only 1:1, 3:4, 16:9",
        ),
        (
            SHAPES,
            r#""width": 1080, "height": 1350"#,
            "no shape 1080x1350, only 1:1, 3:4, 16:9",
        ),
        (
            SHAPES,
            r#""aspect": "3:4", "min_width": 1080"#,
            "3:4 comes as 864x1152: min_width: 864, wanted 1080",
        ),
        (
            SHAPES,
            r#""width": 768, "height": 1024"#,
            "3:4 comes as 864x1152: width: 864, wanted 768; height: 1152, wanted 1024",
        ),
        (
            "prompt_chars = 11",
            r#""min_width": 1"#,
            "the brief has 12 characters, and 11 is the most it takes: give it in parts",
        ),
        (
            "[cannot]",
            r#""seconds": 4"#,
            "how long it gets cannot be set",
        ),
    ] {
        let fx = file_fixture("");
        if limits == "[cannot]" {
            add_limits(&fx, "");
            let cannot = ("[limits]\n", "cannot = [\"seconds\"]\n[limits]\n");
            edit(fx.p.join("prompt/draws.toml"), &[cannot]);
        } else {
            add_limits(&fx, limits);
        }
        let (code, result, _) = order(&fx, &wanted(wishes));
        assert_eq!(code, 1, "{wishes}");
        assert_eq!(result["execution"], "no_offer", "{wishes}");
        assert_eq!(
            result["reason"],
            format!("nobody here can make what is wanted. m1 by a1: {why}")
        );
        assert!(!fx.harness_log.exists(), "{wishes}");
    }
}

/// Only what is known turns an offer down: another spelling of a shape, a shape without a known
/// size, no shape at all and a sheet nobody can read all leave the finished file to decide.
#[test]
fn an_order_that_may_be_met_is_tried() {
    let tall = put("files/a.png", &png(864, 1152));
    let square = put("files/a.png", &png(2048, 2048));
    for (limits, wishes, body) in [
        (SHAPES, r#""aspect": "6:8", "min_width": 800"#, &tall),
        (SHAPES, r#""aspect": "1:1", "min_width": 2000"#, &square),
        (SHAPES, r#""min_width": 2000"#, &square),
        ("inputs = 3", r#""aspect": "3:4""#, &tall),
        ("prompt_chars = 12", r#""aspect": "3:4""#, &tall),
        ("aspects = 5", r#""aspect": "3:4""#, &tall),
    ] {
        let fx = file_fixture(body);
        add_limits(&fx, limits);
        let (code, _, _, stderr) = order_with_stderr(&fx, &wanted(wishes));
        assert_eq!(code, 0, "{limits} {wishes}: {stderr}");
        assert_eq!(
            stderr.contains("the limits of the models are not known"),
            limits == "aspects = 5",
            "{stderr}"
        );
    }
}

/// An offer that is not held back by a sheet takes over from one that is.
#[test]
fn an_offer_that_can_meet_the_order_is_used_instead() {
    let fx = file_fixture(&put("files/a.png", &png(800, 1000)));
    add_second_model(&fx);
    add_limits(&fx, SHAPES);
    let (code, result, _) = order(&fx, &wanted(r#""aspect": "4:5""#));
    assert_eq!(code, 0);
    assert_eq!(result["model"], "m2");
    assert_eq!(fs::read_to_string(&fx.harness_log).unwrap(), "m2\n");
}

#[test]
fn exact_size_and_length_are_checked_where_they_can_be_measured() {
    let exact =
        r#", "want": {"media_types": ["image/png"], "count": 1, "width": 64, "height": 32}"#;
    for (height, code) in [(32, 0), (33, 1)] {
        let fx = file_fixture(&put("files/a.png", &png(64, height)));
        assert_eq!(order(&fx, exact).0, code, "height {height}");
    }
    // Two seconds of sound at 100 bytes a second.
    let wav = [
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x64\0\0\0\x64\0\0\0\x01\0\x08\0".as_slice(),
        b"data\xc8\0\0\0",
        &[0; 200],
    ]
    .concat();
    for (seconds, code) in [("2.05", 0), ("3", 1)] {
        let fx = file_fixture(&put("files/a.wav", &wav));
        let want = format!(
            r#", "want": {{"media_types": ["audio/wav"], "count": 1, "seconds": {seconds}}}"#
        );
        let (got, result, _) = order(&fx, &want);
        assert_eq!(got, code, "{seconds}");
        if code == 0 {
            assert_eq!(result["outputs"][0]["seconds"], 2.0);
        }
    }
    // The length of an MP3 is not measured, so it is not claimed.
    let fx = file_fixture(&put("files/a.mp3", b"ID3\x04\0\0\0\0"));
    let want = r#", "want": {"media_types": ["audio/mpeg"], "count": 1, "seconds": 9}"#;
    let (code, result, _) = order(&fx, want);
    assert_eq!(code, 0);
    assert!(result["outputs"][0].get("seconds").is_none());
}

/// The second attempt gets the original brief and inputs, and nothing the first one left.
#[test]
fn the_next_offer_starts_in_a_fresh_folder() {
    let good = put("files/good.png", &png(1280, 720));
    let bad = put("files/bad.png", &png(10, 10));
    let body = format!(
        "if [ \"$2\" = m1 ]; then\n{bad}echo changed > brief.md\necho changed > inputs/inputs/ref.txt\necho x > left-over\nelse\n[ ! -e left-over ] && [ ! -e files/bad.png ] && grep -q 'do the work' brief.md && grep -q reference-bytes inputs/inputs/ref.txt || exit 1\n{good}fi"
    );
    let fx = file_fixture(&body);
    add_second_model(&fx);
    let (code, result, out) = order(&fx, ONE_PNG);
    assert_eq!(code, 0);
    assert_eq!(result["model"], "m2");
    assert_eq!(result["outputs"][0]["path"], "files/good.png");
    assert_eq!(fs::read_to_string(&fx.harness_log).unwrap(), "m1\nm2\n");
    assert!(out.join("work2/files/good.png").exists());
    assert_eq!(fs::read_dir(out.join("files")).unwrap().count(), 1);
}

/// The same for a text order.
#[test]
fn a_text_retry_does_not_see_the_first_attempts_changes() {
    let fx = logging_fixture("subscription");
    add_second_model(&fx);
    let script = "#!/usr/bin/env bash\ncat > /dev/null\nif [ \"$2\" = m1 ]; then echo changed > brief.md; a=''; else a=$(cat brief.md | head -1); fi\nprintf '{\"result\":\"%s\",\"session_id\":\"s\"}' \"$a\"\n";
    write_exe(&fx.bin.join("stubbin"), script);
    let (code, result, out) = order(&fx, "");
    assert_eq!(code, 0);
    assert_eq!(result["model"], "m2");
    assert_eq!(
        fs::read_to_string(out.join("answer.txt")).unwrap(),
        "do the work"
    );
    assert!(!out.join("work2/files").exists());
}

#[test]
fn a_named_model_is_that_model_or_no_offer() {
    let fx = file_fixture(&put("files/a.png", &png(1280, 720)));
    add_second_model(&fx);
    let (code, result, _) = order(&fx, &format!(r#"{ONE_PNG}, "model": "m2""#));
    assert_eq!(code, 0);
    assert_eq!(result["model"], "m2");
    assert_eq!(fs::read_to_string(&fx.harness_log).unwrap(), "m2\n");
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    for line in journal.lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(row["named"], true, "{row}");
    }

    // Asked for one that fails: no other is tried.
    let fx = file_fixture("");
    add_second_model(&fx);
    let (code, result, _) = order(&fx, &format!(r#"{ONE_PNG}, "model": "m1""#));
    assert_eq!(code, 1);
    assert_eq!(result["execution"], "failed");
    assert_eq!(fs::read_to_string(&fx.harness_log).unwrap(), "m1\n");

    let fx = logging_fixture("subscription");
    let (code, result, _) = order(&fx, r#", "model": "m9""#);
    assert_eq!(code, 1);
    assert_eq!(result["execution"], "no_offer");
    assert_eq!(
        result["reason"],
        "model \"m9\" is not offered for kind \"act\", which has m1"
    );
    assert!(!fx.harness_log.exists());
}

#[test]
fn an_unknown_tier_is_no_offer() {
    let fx = logging_fixture("subscription");
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("\"tier\": \"fast\"", "\"tier\": \"nosuchtier\"");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    assert_eq!(run_job(&fx, &req, &out).status.code(), Some(1));
    let result = read_result(&out);
    assert_eq!(result["execution"], "no_offer");
    assert_eq!(
        result["reason"],
        "unknown tier \"nosuchtier\", the kind has fast"
    );
    assert!(!fx.cage_log.exists());
    assert!(!fx.harness_log.exists());
}

#[test]
fn an_order_without_a_tier_gets_the_default_one() {
    for tier in ["", "\"tier\": \"\","] {
        let fx = logging_fixture("subscription");
        let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
        let body = fs::read_to_string(&req).unwrap();
        let without = body.replace("\"tier\": \"fast\",", tier);
        assert_ne!(without, body);
        fs::write(&req, without).unwrap();
        let out = fx.dir.path().join("out");
        assert_eq!(run_job(&fx, &req, &out).status.code(), Some(0), "{tier:?}");
        let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
        assert!(journal.contains("\"tier\":\"fast\""), "{journal}");
    }
}

#[test]
fn a_type_that_cannot_be_checked_is_no_offer() {
    let fx = logging_fixture("subscription");
    let want = r#", "want": {"media_types": ["image/gif"], "count": 1}"#;
    let (code, result, _) = order(&fx, want);
    assert_eq!(code, 1);
    assert_eq!(result["execution"], "no_offer");
    assert!(!fx.harness_log.exists());
}

fn order_with_stderr(fx: &Fixture, extra: &str) -> (i32, serde_json::Value, PathBuf, String) {
    let req = request_json(fx, &sha256_hex(b"do the work\n"), extra);
    let out = fx.dir.path().join("out");
    let output = run_job(fx, &req, &out);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (
        output.status.code().unwrap(),
        read_result(&out),
        out,
        stderr,
    )
}

fn unchecked_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("cai job: not checked: "))
        .collect()
}

#[test]
fn seed_in_brief_and_unchecked_wishes_reported_on_stderr() {
    let (_, schema) = caic::work_contract::SCHEMAS
        .iter()
        .find(|(name, _)| *name == "result")
        .unwrap();
    let validator = caic::work_contract::validator(schema).unwrap();

    // Film MP4 with every wish plus seed: all appear in brief.md, all reported on stderr.
    let fx = file_fixture(&put("files/clip.mp4", b"\0\0\0\x18ftypisom"));
    let extra = r#", "seed": 42, "want": {"media_types": ["video/mp4"], "count": 1, "aspect": "16:9", "min_width": 640, "width": 1280, "height": 720, "seconds": 5, "tempo": 120, "sound": true, "language": "en", "voice": "alto"}"#;
    let (code, result, out, stderr) = order_with_stderr(&fx, extra);
    assert_eq!(code, 0, "{stderr}");
    assert!(validator.is_valid(&result), "{result}");
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(brief.contains("- seed: 42\n"), "{brief}");
    assert_eq!(
        unchecked_lines(&stderr),
        vec![
            "seed",
            "aspect",
            "min_width",
            "width",
            "height",
            "seconds",
            "tempo",
            "sound",
            "language",
            "voice",
        ]
    );

    // Film WebM length and size are unchecked too.
    let fx = file_fixture(&put("files/clip.webm", b"\x1a\x45\xdf\xa3\x42\x82\x84webm"));
    let extra =
        r#", "want": {"media_types": ["video/webm"], "count": 1, "aspect": "16:9", "seconds": 4}"#;
    let (code, result, _, stderr) = order_with_stderr(&fx, extra);
    assert_eq!(code, 0, "{stderr}");
    assert!(validator.is_valid(&result), "{result}");
    assert_eq!(unchecked_lines(&stderr), vec!["aspect", "seconds"]);

    // MP3 and OGG lengths are unchecked.
    for (name, bytes, mime) in [
        ("a.mp3", &b"ID3\x04\0\0\0\0"[..], "audio/mpeg"),
        ("a.ogg", &b"OggS\0\0\0\0"[..], "audio/ogg"),
    ] {
        let fx = file_fixture(&put(&format!("files/{name}"), bytes));
        let extra = format!(r#", "want": {{"media_types": ["{mime}"], "count": 1, "seconds": 3}}"#);
        let (code, _, _, stderr) = order_with_stderr(&fx, &extra);
        assert_eq!(code, 0, "{mime}: {stderr}");
        assert_eq!(unchecked_lines(&stderr), vec!["seconds"], "{mime}");
    }

    // Text job with seed puts seed in brief and reports seed as not checked.
    let fx = logging_fixture("subscription");
    let (code, result, out, stderr) = order_with_stderr(&fx, r#", "seed": 9"#);
    assert_eq!(code, 0, "{stderr}");
    assert!(validator.is_valid(&result), "{result}");
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(brief.contains("Seed: 9\n"), "{brief}");
    assert_eq!(unchecked_lines(&stderr), vec!["seed"]);

    // Right cases: PNG dimensions and WAV length are checked, so nothing is reported unchecked.
    let fx = file_fixture(&put("files/ok.png", &png(1280, 720)));
    let (code, _, _, stderr) = order_with_stderr(&fx, ONE_PNG);
    assert_eq!(code, 0, "{stderr}");
    assert!(unchecked_lines(&stderr).is_empty(), "{stderr}");

    let wav = [
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x64\0\0\0\x64\0\0\0\x01\0\x08\0".as_slice(),
        b"data\xc8\0\0\0",
        &[0; 200],
    ]
    .concat();
    let fx = file_fixture(&put("files/ok.wav", &wav));
    let (code, _, _, stderr) = order_with_stderr(
        &fx,
        r#", "want": {"media_types": ["audio/wav"], "count": 1, "seconds": 2}"#,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(unchecked_lines(&stderr).is_empty(), "{stderr}");
}

/// A harness that runs `body` and then answers in words.
fn talking_harness(fx: &Fixture, body: &str) {
    let answer = r#"printf '%s' '{"result":"hello answer"}'"#;
    let script = format!("#!/usr/bin/env bash\ncat > /dev/null\n{body}\n{answer}\n");
    write_exe(&fx.bin.join("stubbin"), &script);
}

/// The order in flags, for a harness that runs `body` before it answers in words.
fn asked(body: &str, args: &[&str]) -> (Fixture, std::process::Output) {
    let fx = file_fixture("");
    talking_harness(&fx, body);
    fs::write(fx.work_req.join("order.md"), "Write a line.\n").unwrap();
    fs::write(fx.work_req.join("ref.txt"), "a reference").unwrap();
    // Everything the job puts aside goes here, so what it leaves behind can be seen.
    let passing = fx.dir.path().join("tmp");
    fs::create_dir(&passing).unwrap();
    let out = bare_job_command(&fx)
        .env("TMPDIR", &passing)
        .args(["--kind", "act", "--zone", "public", "--brief", "order.md"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(fs::read_dir(&passing).unwrap().count(), 0);
    (fx, out)
}

/// All files below `dir` that hold `text`.
fn holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    // A folder may go while it is read: that is what the test waits for.
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(holding(&path, text));
        } else if fs::read_to_string(&path).is_ok_and(|held| held.contains(text)) {
            found.push(path);
        }
    }
    found
}

/// SIGKILL leaves `cai` no time for anything, and a confidential brief must not outlive it.
#[test]
fn no_brief_is_left_behind_when_cai_is_killed() {
    let started = "echo $$ > ../../../started; sleep 30";
    let fx = fixture("free", &format!("#!/bin/sh\n{started}\n"), "");
    let passing = fx.dir.path().join("passing");
    fs::create_dir(&passing).unwrap();
    fs::write(fx.work_req.join("order.md"), "Write a line.\n").unwrap();
    let mut cai = bare_job_command(&fx)
        .env("TMPDIR", &passing)
        .args(["--kind", "act", "--zone", "public", "--brief", "order.md"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < end, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    until("the harness has not started", &|| {
        passing.join("started").exists()
    });
    // In the work folder the brief and the order as data, and outside it what is sent to the harness.
    assert_eq!(
        holding(&passing, "Write a line.").len(),
        3,
        "{:?}",
        holding(&passing, "Write a line.")
    );
    cai.kill().unwrap();
    // Nobody who reads the answer waits for whoever clears up.
    let out = cai.wait_with_output().unwrap();
    assert_eq!(out.stdout, b"");
    fs::remove_file(passing.join("started")).unwrap();
    until("something is left", &|| {
        fs::read_dir(&passing).unwrap().count() == 0
    });
}

#[test]
fn an_order_in_flags_prints_the_answer_and_keeps_only_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let body = format!("cat brief.md inputs/ref.txt > {}", seen.display());
    let (fx, out) = asked(&body, &["--input", "ref.txt=the tone to keep"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello answer\n");
    assert_eq!(
        fs::read_to_string(&seen).unwrap(),
        "Write a line.\n\n\nInputs:\n- inputs/ref.txt (the tone to keep)\na reference"
    );
    // The ids are made here; the request is said, for whoever judges the answer names it.
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    let request = row["request_id"].as_str().unwrap();
    assert_eq!(
        request.strip_prefix("r-"),
        row["order_id"].as_str().unwrap().strip_prefix("o-")
    );
    assert!(
        said.contains(&format!("cai job: answered by m1 (request {request})\n")),
        "{said}"
    );
}

#[test]
fn an_order_in_flags_leaves_a_folder_where_one_is_named() {
    let page = put("files/page.html", b"<!doctype html><title>x</title>");
    let (fx, out) = asked(
        &page,
        &["--want", "text/html,image/svg+xml", "--out", "page"],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"");
    let result = read_result(&fx.work_req.join("page"));
    assert_eq!(result["outputs"][0]["path"], "files/page.html");
    assert_eq!(result["outputs"][0]["media_type"], "text/html");
}

/// The brief may come from another program.
#[test]
fn a_brief_is_read_from_standard_input() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let fx = file_fixture("");
    talking_harness(&fx, &format!("cat brief.md > {}", seen.display()));
    let brief = fs::File::create_new(fx.work_req.join("said")).unwrap();
    std::io::Write::write_all(&mut &brief, b"Say it.").unwrap();
    let out = bare_job_command(&fx)
        .args(["--kind", "act", "--zone", "public", "--brief", "-"])
        .stdin(fs::File::open(fx.work_req.join("said")).unwrap())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&seen).unwrap(), "Say it.");
}

#[test]
fn a_slip_in_an_order_is_named_and_starts_nothing() {
    // In flags: by the argument, or by the field of the request they make.
    for (args, why) in [
        (
            &["--aspect", "1:1"][..],
            "--manner describe files: say with --want of which type",
        ),
        (
            &["--want", "image/png", "--aspect", "wide", "--out", "o"],
            "the order is not valid:\n  want.aspect: \"wide\"",
        ),
        (&["--input", "gone.txt"], "cannot read gone.txt"),
        (&["--want", "image/png"], "--out <DIR>"),
        (
            &["--request", "r.json", "--out", "o"],
            "cannot be used with",
        ),
    ] {
        let (fx, out) = asked("", args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains(why), "{said}");
        assert!(!fx.work_req.join("o").exists());
        assert!(!fx.cage_log.exists());
    }
    // Nobody guesses who may see it.
    let fx = file_fixture("");
    fs::write(fx.work_req.join("order.md"), "Write a line.\n").unwrap();
    let out = bare_job_command(&fx)
        .args(["--kind", "act", "--brief", "order.md"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--zone <ZONE>"));

    // In a file: every wrong field at once.
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let text = fs::read_to_string(&req).unwrap();
    let text = text
        .replace("\"public\"", "\"open\"")
        .replace("\"step\"", "\"steps\"");
    fs::write(&req, text).unwrap();
    let out = run_job(&fx, &req, &fx.work_req.join("o"));
    assert_eq!(out.status.code(), Some(2));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains(
            "\n  zone: \"open\" is not one of \"public\", \"private\" or \"confidential\""
        ),
        "{said}"
    );
    assert!(said.contains("\"step\" is a required property"), "{said}");
    assert!(said.contains("'steps' was unexpected"), "{said}");
    assert!(!fx.cage_log.exists());
}

#[test]
fn the_form_of_a_request_can_be_read_without_our_repositories() {
    for (args, title) in [
        (&["job", "schema"][..], "Job request (cida to cai)"),
        (&["job", "schema", "result"], ""),
    ] {
        let out = Command::new(CAI_BIN)
            .env_remove("CAI_CAGE")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let schema: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(schema["title"].as_str().unwrap().contains(title));
    }
}

/// "exit 2" helps nobody. Whoever ordered sees what the harness said; the result and the journal
/// stay in our own words.
#[test]
fn what_a_failed_harness_said_is_on_standard_error_only() {
    let fx = file_fixture("");
    fs::write(fx.work_req.join("order.md"), "Write a line.\n").unwrap();
    let key = "k9".repeat(20);
    write_exe(
        &fx.bin.join("stubbin"),
        &format!(
            "#!/usr/bin/env bash\ncat > /dev/null\necho 'no such model m1 for {key}' >&2\nexit 2\n"
        ),
    );
    let out = bare_job_command(&fx)
        .args([
            "--kind", "act", "--zone", "public", "--brief", "order.md", "--out", "o",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("attempt 1: it said: no such model m1 for [...]\n"),
        "{said}"
    );
    assert!(!said.contains(&key), "{said}");
    let kept = fs::read_to_string(fx.work_req.join("o/result.json")).unwrap()
        + &fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    assert!(!kept.contains("no such model"), "{kept}");
}

fn edit(file: PathBuf, changes: &[(&str, &str)]) {
    let mut text = fs::read_to_string(&file).unwrap();
    for (old, new) in changes {
        assert!(text.contains(old), "{old:?} in {text}");
        text = text.replace(old, new);
    }
    fs::write(file, text).unwrap();
}

/// Opens a second way to every model of `fx`: `ask`, a question without tools, stands first, and
/// behind it `a1`, the harness. The kind asks for no tools.
fn open_both_ways(fx: &Fixture) {
    edit(
        fx.v.join("vend.toml"),
        &[
            (
                "[[access]]\nid = \"a1\"\n",
                "[[access]]\nid = \"ask\"\nharness = \"stub\"\npath = \"g\"\ntools = false\n\
                 [[access]]\nid = \"a1\"\ntools = true\n",
            ),
            ("access = [\"a1\"]", "access = [\"ask\", \"a1\"]"),
        ],
    );
    edit(fx.a.join("acc1.toml"), &[("[\"a1\"]", "[\"ask\", \"a1\"]")]);
    edit(
        fx.p.join("kinds/act.toml"),
        &[("tools = true", "tools = false")],
    );
    let ask = r#"
[[launches]]
id = "ask"
maker = "mk1"
argv = ["stubbin", "ask", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 30
"#;
    fs::write(
        fx.cards.join("stub.toml"),
        minimal_card("stub", "stubbin", "a1", "mk1", ask),
    )
    .unwrap();
}

/// Both ways, with a program that notes the way and the model, runs `body` and says `reply`.
fn both_ways_fixture(body: &str, reply: &serde_json::Value) -> Fixture {
    let fx = logging_fixture("subscription");
    open_both_ways(&fx);
    let said = fx.dir.path().join("reply.json");
    fs::write(&said, reply.to_string()).unwrap();
    let script = format!(
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$1 $2\" >> '{}'\ncat > /dev/null\n{body}\ncat '{}'\n",
        fx.harness_log.display(),
        said.display()
    );
    write_exe(&fx.bin.join("stubbin"), &script);
    fx
}

fn ways(fx: &Fixture) -> String {
    fs::read_to_string(&fx.harness_log).unwrap()
}

#[test]
fn what_an_answer_can_be_is_asked_directly_and_the_answer_is_the_file() {
    let drawing = "<svg viewBox=\"0 0 4 3\"/>\n";
    let reply = serde_json::json!({"result": format!("```svg\n{drawing}```")});
    let fx = both_ways_fixture("", &reply);
    let want = r#", "want": {"media_types": ["image/svg+xml"], "count": 1}"#;
    let (code, result, out) = order(&fx, want);
    assert_eq!(code, 0);
    assert_eq!(ways(&fx), "ask m1\n");
    assert_eq!(result["outputs"][0]["path"], "files/output.svg");
    assert_eq!(result["outputs"][0]["media_type"], "image/svg+xml");
    assert!(result.get("output").is_none());
    assert_eq!(
        fs::read_to_string(out.join("files/output.svg")).unwrap(),
        drawing
    );
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(
        brief.contains("Your answer is taken as this file"),
        "{brief}"
    );
    assert!(!brief.contains("folder"), "{brief}");

    // An answer that is something else misses like any other file.
    let fx = both_ways_fixture("", &serde_json::json!({"result": "Here it is: a circle."}));
    let (code, result, _) = order(&fx, want);
    assert_eq!(code, 1);
    assert_eq!(result["failure_class"], "harness");
    assert_eq!(
        result["reason"],
        "media_types: text/plain, wanted image/svg+xml"
    );

    // Words are asked for the same way.
    let fx = both_ways_fixture("", &serde_json::json!({"result": "hello"}));
    let (code, _, out) = order(&fx, "");
    assert_eq!((code, ways(&fx).as_str()), (0, "ask m1\n"));
    assert_eq!(fs::read_to_string(out.join("answer.txt")).unwrap(), "hello");
}

#[test]
fn what_only_tools_can_make_or_open_goes_through_the_harness() {
    let empty = serde_json::json!({"result": ""});
    let fx = both_ways_fixture(&put("files/a.png", &png(1280, 720)), &empty);
    let (code, result, out) = order(&fx, ONE_PNG);
    assert_eq!((code, ways(&fx).as_str()), (0, "--model m1\n"));
    assert_eq!(result["outputs"][0]["path"], "files/a.png");
    let brief = fs::read_to_string(out.join("work/brief.md")).unwrap();
    assert!(brief.contains("into the folder `files/`"), "{brief}");

    // An archive: nothing a model reads by itself.
    let fx = both_ways_fixture("", &serde_json::json!({"result": "opened"}));
    fs::write(fx.work_req.join("order.md"), "What is in it?").unwrap();
    fs::write(fx.work_req.join("a.zip"), b"PK\x03\x04\0\0").unwrap();
    let out = bare_job_command(&fx)
        .args(["--kind", "act", "--zone", "public", "--brief", "order.md"])
        .args(["--input", "a.zip=the archive"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(ways(&fx), "--model m1\n");
}

#[test]
fn work_that_is_checked_in_the_folder_goes_through_the_harness() {
    let fx = both_ways_fixture("", &serde_json::json!({"result": "done"}));
    fs::write(fx.work_req.join("order.md"), "Repair it.").unwrap();
    let out = places_command(&fx)
        .args(["job", "climb", "--kind", "act", "--zone", "public"])
        .args(["--brief", "order.md", "--gate", "true"])
        .args(cage_and_runs(&fx))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(ways(&fx), "--model m1\n");
}

#[test]
fn a_picture_goes_only_to_a_model_that_sees_it() {
    let fx = both_ways_fixture("", &serde_json::json!({"result": "a red square"}));
    let vendor = fx.v.join("vend.toml");
    let mut text = fs::read_to_string(&vendor).unwrap();
    text.push_str(
        "[[models]]\nid = \"m2\"\nmaker = \"mk1\"\ncontext_tokens = 100000\n\
         inputs = [\"image\"]\naccess = [\"ask\", \"a1\"]\nquota_group = \"g1\"\n",
    );
    fs::write(vendor, text).unwrap();
    let kind = fx.p.join("kinds/act.toml");
    let mut text = fs::read_to_string(&kind).unwrap();
    text.push_str("[[tiers.candidates]]\naccount = \"acc1\"\nmodel = \"m2\"\n");
    fs::write(kind, text).unwrap();
    fs::write(fx.work_req.join("order.md"), "What do you see?").unwrap();
    fs::write(fx.work_req.join("a.png"), png(4, 4)).unwrap();
    let out = bare_job_command(&fx)
        .args(["--kind", "act", "--zone", "public", "--brief", "order.md"])
        .args(["--input", "a.png=the picture"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert_eq!(ways(&fx), "ask m2\n");
    assert!(said.contains("input of kind image"), "{said}");
}

#[test]
fn a_provider_that_is_away_is_not_asked_again_for_its_other_models() {
    let away = r#"if [ "$2" = m1 ]; then
printf '%s' '{"is_error":true,"error":{"type":"network_error","message":"network error: no connection"}}'
exit 1
fi"#;
    let fx = both_ways_fixture(away, &serde_json::json!({"result": "hello"}));
    let vendor = fx.v.join("vend.toml");
    let mut text = fs::read_to_string(&vendor).unwrap();
    text.push_str(
        "[[models]]\nid = \"m2\"\nmaker = \"mk1\"\ncontext_tokens = 100000\n\
         access = [\"ask\", \"a1\"]\nquota_group = \"g1\"\n",
    );
    fs::write(vendor, text).unwrap();
    // The same models at another account, which answers.
    let account = fs::read_to_string(fx.a.join("acc1.toml")).unwrap();
    fs::write(fx.a.join("acc2.toml"), account.replace("acc1/", "acc2/")).unwrap();
    fs::write(
        fx.p.join("order.toml"),
        "account_order = [\"acc1\", \"acc2\"]\n",
    )
    .unwrap();
    let kind = fx.p.join("kinds/act.toml");
    let mut text = fs::read_to_string(&kind).unwrap();
    for account in ["acc1", "acc2"] {
        text.push_str(&format!(
            "[[tiers.candidates]]\naccount = \"{account}\"\nmodel = \"m2\"\n"
        ));
    }
    fs::write(kind, text).unwrap();
    let (code, result, _, said) = order_with_stderr(&fx, "");
    assert_eq!(code, 0, "{said}");
    assert_eq!(result["model"], "m2");
    assert_eq!(ways(&fx), "ask m1\nask m2\n");
    assert!(
        said.contains("its provider could not be reached in attempt 1"),
        "{said}"
    );
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(last["account"], "acc2");
}

#[test]
fn more_than_a_model_can_read_at_once_is_not_sent_to_it() {
    let fx = both_ways_fixture("", &serde_json::json!({"result": "hello"}));
    let vendor = fx.v.join("vend.toml");
    let text = fs::read_to_string(&vendor).unwrap();
    let small = text.replace("context_tokens = 100000", "context_tokens = 9000");
    fs::write(&vendor, small).unwrap();
    let ask = |brief: &str| {
        fs::write(fx.work_req.join("order.md"), brief).unwrap();
        let out = bare_job_command(&fx)
            .args(["--kind", "act", "--zone", "public", "--brief", "order.md"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code().unwrap(), said)
    };
    assert_eq!(ask("Short.").0, 0);
    let (code, said) = ask(&"far too long ".repeat(1000));
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("it reads 9000 tokens at once"), "{said}");
}

/// The brief is the text to speak, so nothing may be added to it, and how it should sound stands
/// beside it.
#[test]
fn a_text_to_speak_reaches_its_program_word_for_word() {
    let fx = logging_fixture("subscription");
    edit(
        fx.v.join("vend.toml"),
        &[
            (
                "[[access]]\nid = \"a1\"\n",
                "[[access]]\nid = \"say\"\nharness = \"say\"\npath = \"g\"\ntools = true\n\
                 [[access]]\nid = \"a1\"\n",
            ),
            (
                "[[models]]\n",
                "[[models]]\nid = \"mouth\"\nmaker = \"mk2\"\naccess = [\"say\"]\n\
                 quota_group = \"g1\"\n[[models]]\n",
            ),
        ],
    );
    edit(fx.a.join("acc1.toml"), &[("[\"a1\"]", "[\"say\", \"a1\"]")]);
    let kind = "text-to-speech";
    let profile = fx.p.join(format!("kinds/{kind}.toml"));
    fs::copy(fx.p.join("kinds/act.toml"), &profile).unwrap();
    edit(
        profile,
        &[
            ("\"act\"", &format!("{kind:?}")),
            ("model = \"m1\"", "model = \"mouth\""),
        ],
    );
    let card = minimal_card("say", "saybin", "say", "mk2", "");
    fs::write(fx.cards.join("say.toml"), card).unwrap();
    let seen = fx.dir.path().join("seen.json");
    let sound = put("files/speech.ogg", b"OggS\0\0\0\0");
    write_exe(
        &fx.bin.join("saybin"),
        &format!(
            "#!/usr/bin/env bash\ncat > /dev/null\ncp order.json '{}'\n{sound}\n\
             printf '%s' '{{\"result\":\"kore, puck\"}}'\n",
            seen.display()
        ),
    );
    let text = "Anna: Gr\u{fc}ezi!\nBen: Guten Tag.\n";
    fs::write(fx.work_req.join("talk.txt"), text).unwrap();

    let out = bare_job_command(&fx)
        .args(["--kind", kind, "--zone", "public", "--brief", "talk.txt"])
        .args(["--want", "audio/ogg", "--language", "de", "--out", "o"])
        .args(["--voice", "Ben=puck", "--voice", "Anna=kore"])
        .args(["--manner", "calm"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    let order: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&seen).unwrap()).unwrap();
    assert_eq!(order["brief"], text);
    let voices = serde_json::json!({"Anna": "kore", "Ben": "puck"});
    assert_eq!(order["want"]["speakers"], voices);
    assert_eq!(order["want"]["manner"], "calm");
    assert_eq!(order["want"]["voice"], serde_json::Value::Null);
    let result = read_result(&fx.work_req.join("o"));
    assert_eq!(result["model"], "mouth");
    assert_eq!(result["outputs"][0]["media_type"], "audio/ogg");
    assert_eq!(unchecked_lines(&said), ["language", "speakers", "manner"]);
}

#[test]
fn a_recording_goes_to_a_program_that_reads_the_order_as_data() {
    // Besides the model that reads there is one that listens, and its program takes no brief.
    let fx = logging_fixture("subscription");
    edit(
        fx.v.join("vend.toml"),
        &[
            (
                "[[access]]\nid = \"a1\"\n",
                "[[access]]\nid = \"hear\"\nharness = \"hear\"\npath = \"r\"\ntools = false\n\
                 [[access]]\nid = \"a1\"\n",
            ),
            (
                "[[models]]\n",
                "[[models]]\nid = \"ear\"\nmaker = \"mk2\"\ninputs = [\"audio\"]\n\
                 access = [\"hear\"]\nquota_group = \"g1\"\n[[models]]\n",
            ),
        ],
    );
    edit(
        fx.a.join("acc1.toml"),
        &[("[\"a1\"]", "[\"hear\", \"a1\"]")],
    );
    let kind = "automatic-speech-recognition";
    let profile = fx.p.join(format!("kinds/{kind}.toml"));
    fs::copy(fx.p.join("kinds/act.toml"), &profile).unwrap();
    // The one that reads stands first and cannot do it.
    let ear = "model = \"m1\"\n[[tiers.candidates]]\naccount = \"acc1\"\nmodel = \"ear\"";
    edit(
        profile,
        &[
            ("\"act\"", &format!("{kind:?}")),
            ("tools = true", "tools = false"),
            ("model = \"m1\"", ear),
        ],
    );
    let card = minimal_card("hear", "hearbin", "hear", "mk2", "");
    let card = card.replace("output = \"claude-json\"", "output = \"text\"");
    fs::write(fx.cards.join("hear.toml"), card).unwrap();
    let seen = fx.dir.path().join("seen.json");
    let subtitles = "WEBVTT\n\n00:00.000 --> 00:01.000\nGuten Tag.\n";
    fs::write(fx.dir.path().join("subtitles"), subtitles).unwrap();
    write_exe(
        &fx.bin.join("hearbin"),
        &format!(
            "#!/usr/bin/env bash\ncat > /dev/null\ncp order.json '{}'\necho loading >&2\n\
             echo 'note: a part is missing' >&2\ncat '{}'\n",
            seen.display(),
            fx.dir.path().join("subtitles").display()
        ),
    );
    let talk = b"\0\0\0\x18ftypM4A \xff\0";
    fs::write(fx.work_req.join("talk.m4a"), talk).unwrap();

    let out = bare_job_command(&fx)
        .args(["--kind", kind, "--zone", "public", "--input", "talk.m4a"])
        .args(["--language", "de", "--want", "text/vtt", "--out", "o"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    let order = || -> serde_json::Value {
        let text = fs::read_to_string(&seen).unwrap();
        fs::remove_file(&seen).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let read = order();
    let input = serde_json::json!({
        "path": "inputs/talk.m4a",
        "media_type": "application/octet-stream",
        "role": "input",
        "language": "de",
    });
    assert_eq!(read["kind"], kind);
    assert_eq!(read["inputs"], serde_json::json!([input]));
    assert_eq!(read["want"]["media_types"], serde_json::json!(["text/vtt"]));
    assert_eq!(read["want"]["language"], serde_json::Value::Null);
    let folder = fx.work_req.join("o");
    let result = read_result(&folder);
    assert_eq!(result["model"], "ear");
    let file = &result["outputs"][0];
    assert_eq!(file["media_type"], "text/vtt");
    let made = fs::read_to_string(folder.join(file["path"].as_str().unwrap())).unwrap();
    assert_eq!(made, subtitles);
    // What the program has to say about its work reaches the sender, the rest of its talk does not.
    assert!(
        said.contains("it said: note: a part is missing\n"),
        "{said}"
    );
    assert!(!said.contains("loading"), "{said}");
    assert!(!fx.harness_log.exists(), "{said}");

    // The same from a program of ours, which writes the request itself.
    let req = request_json(&fx, &sha256_hex(b"do the work\n"), "");
    let mut request: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&req).unwrap()).unwrap();
    request["kind"] = kind.into();
    request["inputs"] = serde_json::json!([{
        "path": "talk.m4a",
        "sha256": sha256_hex(talk),
        "media_type": "audio/mp4",
        "role": "a talk",
        "language": "de-CH",
    }]);
    fs::write(&req, request.to_string()).unwrap();
    let folder = fx.dir.path().join("out");
    let out = run_job(&fx, &req, &folder);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(order()["inputs"][0]["language"], "de-CH");
    assert_eq!(
        fs::read_to_string(folder.join("answer.txt")).unwrap(),
        subtitles
    );
}
