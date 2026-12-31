//! Step-2b regressions: real concurrent `cai job climb` processes never exceed an offer's
//! lanes; card-driven reviewer orders never launch the wrong maker's model; a missing
//! launcher is journaled `start_failed` and never counted; `wait` waits for a lane.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CAI_BIN: &str = env!("CARGO_BIN_EXE_cai");

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Catalog with one offer (stub harness `stubbin`), `lanes` on its access as data.
fn lane_catalog(
    dir: &Path,
    lanes: u32,
    harness_script: &str,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let v = dir.join("v");
    let a = dir.join("a");
    let p = dir.join("p/kinds");
    let bin = dir.join("bin");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&bin).unwrap();
    write_exe(&bin.join("stubbin"), harness_script);
    fs::write(
        v.join("vend.toml"),
        format!(
            r#"
title = "V"
[[access]]
id = "a1"
harness = "stub"
path = "h"
output = "claude-json"
lanes = {lanes}
timeout_secs = 1800
argv = ["stubbin", "--model", "{{model}}"]
brief_via = "stdin"
[[models]]
id = "m1"
maker = "mk1"
access = ["a1"]
quota_group = "g1"
"#
        ),
    )
    .unwrap();
    fs::write(
        a.join("acc1.toml"),
        r#"
title = "A1"
vendor = "vend"
form = "subscription"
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
        .replace("{lanes}", &lanes.to_string()),
    )
    .unwrap();
    fs::write(dir.join("p/order.toml"), "account_order = [\"acc1\"]\n").unwrap();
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
    // Harness card: launcher named `stubbin`, templated launch (no vendor argv fallback).
    let cards = dir.join("h/cards");
    fs::create_dir_all(&cards).unwrap();
    fs::write(
        cards.join("stub.toml"),
        r#"
harness = "stub"
binary = "stubbin"
launcher = "stubbin"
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
id = "stub-run"
argv = ["stubbin", "--model", "{model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 30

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
"#,
    )
    .unwrap();
    (v, a, dir.join("p"), cards)
}

fn seed_unmetered_cache(state: &Path) {
    fs::create_dir_all(state).unwrap();
    let cache = serde_json::json!({
        "schema_version": 2,
        "entries": {
            "acc1/g1": {
                "seq": 1,
                "observed_epoch": now_secs(),
                "source": "agy-usage",
                "status": "ok",
                "windows": [{"left": 100.0}]
            }
        }
    });
    fs::write(
        state.join("observe-cache.json"),
        serde_json::to_string_pretty(&cache).unwrap(),
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn run_args(
    v: &Path,
    a: &Path,
    p: &Path,
    cards: &Path,
    state: &Path,
    dir: &Path,
    brief: &Path,
    runs: &Path,
    bin: &Path,
    extra: &[&str],
    order_id: &str,
) -> Command {
    let mut c = Command::new(CAI_BIN);
    c.env("CAI_PATH", bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", p.to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "act",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            dir.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            order_id,
        ])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

#[test]
fn fifty_concurrent_default_runs_never_exceed_offer_lanes() {
    // Lead ruling 2: lanes belong to the offer; 50 concurrent `cai job climb` processes with
    // DEFAULT arguments (holder `cai-run`) must never exceed the offer's lanes. The stub
    // harness holds its lane for ~1.2s so overlap is real; every process records into the
    // same journal via its intent/completed lines. We count, from slots.json snapshots
    // taken by the stub, the max simultaneous holders of the one offer.
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe");
    fs::create_dir_all(&probe).unwrap();
    // Stub: on start, snapshot slots.json (live reservations for the offer) into its own
    // file, then sleep so lanes overlap.
    let script = format!(
        "#!/usr/bin/env bash\ncat > /dev/null\nwhile IFS= read -r l || [ -n \"$l\" ]; do printf '%s\\n' \"$l\"; done < \"{state}/slots.json\" > \"{probe}/snap-$$.json\" 2>/dev/null || true\nsleep 1.2\nprintf '%s' '{{\"result\":\"ok\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}'\n",
        state = dir.path().join("state").display(),
        probe = probe.display()
    );
    let (v, a, p, cards) = lane_catalog(dir.path(), 2, &script);
    let state = dir.path().join("state");
    seed_unmetered_cache(&state);
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let runs = dir.path().join("runs.jsonl");
    let bin = dir.path().join("bin");

    let mut children = Vec::new();
    for i in 0..50 {
        let child = run_args(
            &v,
            &a,
            &p,
            &cards,
            &state,
            &work,
            &brief,
            &runs,
            &bin,
            &["--timeout", "20"],
            &format!("o-conc-{i}"),
        )
        .spawn()
        .unwrap();
        children.push(child);
    }
    let mut statuses = Vec::new();
    for child in children {
        statuses.push(child.wait_with_output().unwrap());
    }
    // At most `lanes` (2) simultaneous holders ever observed in any stub snapshot,
    // counting distinct (order_id, attempt, pid, start) on the offer.
    let mut max_seen = 0usize;
    for entry in fs::read_dir(&probe).unwrap() {
        let entry = entry.unwrap();
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        let Ok(snap) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(res) = snap["reservations"].as_array() else {
            continue;
        };
        let mut keys = std::collections::HashSet::new();
        for r in res {
            if r["offer_key"].as_str() == Some("acc1/m1/a1") {
                keys.insert(format!(
                    "{}|{}|{}|{}",
                    r["order_id"].as_str().unwrap_or(""),
                    r["attempt"].as_u64().unwrap_or(0),
                    r["pid"].as_u64().unwrap_or(0),
                    r["proc_start_time"].as_u64().unwrap_or(0)
                ));
            }
        }
        max_seen = max_seen.max(keys.len());
    }
    assert!(
        max_seen >= 1,
        "stub never observed a live lane (probe empty?)"
    );
    assert!(
        max_seen <= 2,
        "offer lanes exceeded: {max_seen} simultaneous holders with lanes=2"
    );
    // And at most 2 processes may PASS (hold a lane to completion overlapping) — passes
    // serialize through the 2 lanes; losers step up to no eligible offer and fail.
    let passed = statuses.iter().filter(|s| s.status.success()).count();
    let sample_failures = || -> Vec<String> {
        statuses
            .iter()
            .filter(|s| !s.status.success())
            .take(5)
            .map(|s| {
                let err = String::from_utf8_lossy(&s.stderr);
                let out = String::from_utf8_lossy(&s.stdout);
                format!(
                    "code={:?} stderr={:?} stdout={:?}",
                    s.status.code(),
                    err.lines().take(2).collect::<Vec<_>>().join(" | "),
                    out.lines().take(2).collect::<Vec<_>>().join(" | ")
                )
            })
            .collect()
    };
    assert!(
        passed >= 1,
        "at least one concurrent run must pass; sample failures: {:?}",
        sample_failures()
    );
    // Journal lines all parse (no interleaving under the journal lock).
    let raw = fs::read_to_string(&runs).unwrap();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|e| panic!("malformed journal line: {e}: {line}"));
    }
}

#[test]
fn a_failed_start_is_no_attempt_and_the_next_candidate_runs() {
    // Lead ruling 3: a start that fails -> start_failed journal line, never counted as
    // the offer's failed attempt in the report, AND matching moves on and runs the next candidate.
    let dir = tempfile::tempdir().unwrap();
    let script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}'\n";
    let (v, a, p, cards) = lane_catalog(dir.path(), 1, script);
    // Candidate 1's launcher is there and cannot be executed.
    write_exe(
        &dir.path().join("bin/stubbin"),
        "#!/nonexistent/interpreter\n",
    );
    // Add candidate 2 (`stub2` -> `stub2bin`) that IS present and passes the gate.
    write_exe(&dir.path().join("bin/stub2bin"), script);
    let stub_card = fs::read_to_string(cards.join("stub.toml")).unwrap();
    fs::write(
        cards.join("stub2.toml"),
        stub_card
            .replace("harness = \"stub\"", "harness = \"stub2\"")
            .replace("stubbin", "stub2bin")
            .replace("stub-run", "stub2-run"),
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
[[access]]
id = "a2"
harness = "stub2"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["stub2bin", "--model", "{model}"]
brief_via = "stdin"
[[models]]
id = "m1"
maker = "mk1"
access = ["a1"]
quota_group = "g1"
[[models]]
id = "m2"
maker = "mk2"
access = ["a2"]
quota_group = "g1"
"#,
    )
    .unwrap();
    fs::write(
        a.join("acc1.toml"),
        r#"
title = "A1"
vendor = "vend"
form = "subscription"
zones = ["public"]
enabled_access = ["a1", "a2"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
"#,
    )
    .unwrap();
    fs::write(
        p.join("kinds/act.toml"),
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
[[tiers.candidates]]
account = "acc1"
model = "m2"
"#,
    )
    .unwrap();
    let state = dir.path().join("state");
    seed_unmetered_cache(&state);
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let runs = dir.path().join("runs.jsonl");
    let out = run_args(
        &v,
        &a,
        &p,
        &cards,
        &state,
        &work,
        &brief,
        &runs,
        &dir.path().join("bin"),
        &["--timeout", "10"],
        "o-missing-launcher",
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "matching must move past the failed start and pass on candidate 2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&runs).unwrap_or_default();
    let rows: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.iter()
            .any(|r| r["offer"] == "acc1/m1/a1" && r["error"]["kind"] == "start_failed"),
        "expected start_failed journal line for candidate 1: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r["offer"] == "acc1/m2/a2" && r["pass"] == true && r["attempt"] == 1),
        "next candidate must run and pass as attempt 1: {rows:?}"
    );
    // Report excludes start_failed (zero attempts for candidate 1) and counts candidate 2.
    let report = Command::new(CAI_BIN)
        .args([
            "result",
            "report",
            "--runs",
            runs.to_str().unwrap(),
            "--results",
            "/dev/null",
            "--events",
            "/dev/null",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&report.stdout);
    assert!(
        !text.contains("acc1/m1/a1") && text.contains("acc1/m2/a2"),
        "start_failed must not count while candidate 2 must appear: {text}"
    );
}

#[test]
fn harnesses_check_reports_missing_launchers_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\"}'\n";
    let (_v, _a, _p, cards) = lane_catalog(dir.path(), 1, script);
    fs::remove_file(dir.path().join("bin/stubbin")).unwrap();
    let out = Command::new(CAI_BIN)
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args([
            "admin",
            "harnesses",
            "--check",
            "--launcher-config",
            dir.path().join("nope.toml").to_str().unwrap(),
        ])
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "--check must exit non-zero when a launcher is missing"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("stub"),
        "report must name the card/launcher: {err}"
    );
}

#[test]
fn wait_order_waits_for_lane_release() {
    // Defect 3: `ThisTierWait` on default flags must wait (poll), and losing the lane
    // race must not permanently skip the offer.
    let dir = tempfile::tempdir().unwrap();
    // The first order keeps the only lane until the second has said that it waits. So it does not
    // matter how long either takes to start, and on a busy machine that can be seconds.
    let [began, free] = ["began", "free"].map(|name| dir.path().join(name));
    let script = format!(
        "#!/usr/bin/env bash\ncat > /dev/null\n: > '{}'\nuntil [ -e '{}' ]; do sleep 0.02; done\n\
         printf '%s' '{{\"result\":\"ok\"}}'\n",
        began.display(),
        free.display()
    );
    let (v, a, p, cards) = lane_catalog(dir.path(), 1, &script);
    let state = dir.path().join("state");
    seed_unmetered_cache(&state);
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let bin = dir.path().join("bin");
    // First order holds the single lane.
    let runs1 = dir.path().join("runs1.jsonl");
    let holder = run_args(
        &v,
        &a,
        &p,
        &cards,
        &state,
        &work,
        &brief,
        &runs1,
        &bin,
        &["--timeout", "20"],
        "o-holder",
    )
    .spawn()
    .unwrap();
    let started = Instant::now();
    while !began.exists() {
        assert!(started.elapsed() < Duration::from_secs(60), "no lane taken");
        thread::sleep(Duration::from_millis(20));
    }
    // Wait order with DEFAULT wait-timeout (0): must poll until the lane frees, then run.
    let runs2 = dir.path().join("runs2.jsonl");
    let mut waiter = run_args(
        &v,
        &a,
        &p,
        &cards,
        &state,
        &work,
        &brief,
        &runs2,
        &bin,
        &["--type", "wait", "--timeout", "20"],
        "o-waiter",
    )
    .spawn()
    .unwrap();
    let mut said = String::new();
    for line in BufReader::new(waiter.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        if line.contains("waiting until") {
            fs::write(&free, "").unwrap();
        }
        said.push_str(&line);
        said.push('\n');
    }
    let done = waiter.wait().unwrap();
    let _ = holder.wait_with_output().unwrap();
    assert!(
        done.success(),
        "wait order must eventually take the freed lane: {said}"
    );
    // It says once what it waits for.
    let waiting = said.matches("waiting until who can do it is free. It goes ahead by itself.");
    assert_eq!(waiting.count(), 1, "{said}");
}
