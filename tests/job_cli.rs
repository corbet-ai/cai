//! `cai job`: one job-request file in, one result file out. All runs use a
//! stub harness and a stub cage that records its arguments.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    sha256(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(data: &[u8]) -> Vec<u8> {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bitlen = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = Vec::new();
    for v in h {
        out.extend_from_slice(&v.to_be_bytes());
    }
    out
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
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" > \"{}\"\nprintf '%s\\n' \"$(pwd)\" >> \"{}\"\nshift\nexec \"$@\"\n",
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
        p.join("rote.toml"),
        r#"
kind = "rote"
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
  "kind": "rote",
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
    let state = fx.dir.path().join("state");
    let mut command = Command::new(CAI_BIN);
    command
        .env("CAI_PATH", &fx.bin)
        .args(["--vendors", fx.v.to_str().unwrap()])
        .args(["--accounts", fx.a.to_str().unwrap()])
        .args(["--profiles", fx.p.to_str().unwrap()])
        .args(["--harnesses-dir", fx.cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "--request",
            request.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--cage",
            fx.cage.to_str().unwrap(),
            "--runs",
            fx.dir.path().join("runs.jsonl").to_str().unwrap(),
        ]);
    command
}

fn read_result(out: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap()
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
    // The journal never carries the answer text.
    let journal = fs::read_to_string(fx.dir.path().join("runs.jsonl")).unwrap();
    assert!(!journal.contains("hello answer"), "journal: {journal}");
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
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, ",\n  \"price_limit\": \"any\"");
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
}

#[test]
fn workspace_is_no_offer_and_never_starts() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
}

#[test]
fn repository_is_no_offer_and_never_starts() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
}

#[test]
fn credits_alone_is_no_offer_and_never_starts() {
    let fx = fixture(
        "credits",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
    let fx = fixture(
        "metered",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
}

#[test]
fn unknown_zone_is_no_offer_and_never_starts() {
    // The schema allows only the three zones; an unknown zone is refused by
    // validation (exit 2, no result). The job code maps any other zone string
    // to no_offer as defence in depth.
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
    let _ = &mut req;
}

#[test]
fn unknown_kind_is_no_offer_and_never_starts() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let body = fs::read_to_string(&req)
        .unwrap()
        .replace("\"rote\"", "\"nosuchkind\"");
    fs::write(&req, body).unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read_result(&out)["execution"], "no_offer");
    assert!(!fx.cage_log.exists());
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
    assert_eq!(result["failure_class"], "harness");
}

#[test]
fn symlinked_input_is_refused_and_never_starts() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
}

#[test]
fn wrong_hash_is_refused_and_never_starts() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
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
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    // Corrupt the input after the request was written.
    fs::write(fx.work_req.join("inputs/ref.txt"), b"tampered").unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fx.cage_log.exists());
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
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
    let brief_sha = sha256_hex(b"do the work\n");
    let req = request_json(&fx, &brief_sha, "");
    let out = fx.dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!fx.cage_log.exists());
}

#[test]
fn invalid_request_is_refused_without_result() {
    let fx = fixture(
        "subscription",
        &good_harness_script(Path::new("/tmp/nope.log")),
        "",
    );
    let req = fx.work_req.join("job.json");
    fs::write(&req, "{\"version\": 2}\n").unwrap();
    let out = fx.dir.path().join("out");
    let output = run_job(&fx, &req, &out);
    assert_eq!(output.status.code(), Some(2));
    assert!(!out.join("result.json").exists());
    assert!(!fx.cage_log.exists());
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
}
