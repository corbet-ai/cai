//! Step-2c regression suite: reproduces and guards every blocking defect from Review 2
//! and every lead ruling.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a test waits for another process. It is below the 30 s the stand-ins sleep, so a
/// signal that was not forwarded still fails the test.
const PATIENCE: Duration = Duration::from_secs(25);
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

fn is_pid_live(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rparen) = stat.rfind(')') else {
        return false;
    };
    let state = stat
        .get(rparen + 2..)
        .and_then(|s| s.split_ascii_whitespace().next())
        .and_then(|s| s.chars().next());
    !matches!(state, Some('Z' | 'X' | 'x'))
}

fn is_pgid_live(pgid: u32) -> bool {
    cai::s::is_pgid_alive(pgid)
}

fn send_sig(pid: u32, sig_flag: &str) {
    let st = Command::new("kill")
        .args([sig_flag, &pid.to_string()])
        .status()
        .unwrap();
    assert!(st.success(), "kill {sig_flag} {pid} failed");
}

fn wait_until<F: FnMut() -> bool>(max_wait: Duration, mut pred: F) -> bool {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    pred()
}

fn wait_for_file(path: &Path, max_wait: Duration) -> String {
    assert!(
        wait_until(max_wait, || {
            fs::read_to_string(path)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        }),
        "timed out waiting for {}",
        path.display()
    );
    fs::read_to_string(path).unwrap()
}

struct ChildCleanup {
    child: Option<Child>,
    extra_pgids: Vec<u32>,
}

impl ChildCleanup {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            extra_pgids: Vec::new(),
        }
    }

    fn track_pgid(&mut self, pgid: u32) {
        self.extra_pgids.push(pgid);
    }

    fn wait_exit(&mut self, max_wait: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + max_wait;
        let child = self.child.as_mut()?;
        while Instant::now() < deadline {
            if let Ok(Some(st)) = child.try_wait() {
                let _ = self.child.take();
                return Some(st);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for ChildCleanup {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for pgid in self.extra_pgids.drain(..) {
            if pgid > 1 {
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{pgid}")])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

fn minimal_card(harness: &str, binary: &str, launch_id: &str, maker: Option<&str>) -> String {
    let maker_line = match maker {
        Some(m) => format!("maker = \"{m}\"\n"),
        None => String::new(),
    };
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
{maker_line}argv = ["{binary}", "--model", "{{model}}"]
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
"#
    )
}

fn remote_card_toml() -> &'static str {
    r#"harness = "claude-remote"
binary = "claude"
launcher = "ssh"
version = "Claude Code on the remote over ssh (same CLI)"
headless = "ssh remote-host \"cd {workdir} && env -u CLAUDE_CONFIG_DIR timeout {timeout_s} claude -p --dangerously-skip-permissions --output-format json --model {model}\" (brief on stdin; never in argv)"
model_flag = "--model"
list_models = "none"
permissions_flag = "--dangerously-skip-permissions"
environment = ["CLAUDE_CONFIG_DIR"]
login = "The CLI must already be signed in on that host; `cai` never holds its credentials."
quota_reading = "none"
notes = "Started over ssh with env -u CLAUDE_CONFIG_DIR so the default configuration of the remote is used. Binary is the launcher name `ssh`; the remote command runs `claude`. `remote-host` is a placeholder for your own host."
review_only = false
maker = "anthropic"

env_unset = ["CLAUDE_CONFIG_DIR"]

[[launches]]
id = "claude-remote-ssh"
maker = "anthropic"
argv = ["ssh", "{host}", "cd {remote_workdir}/repo && env -u CLAUDE_CONFIG_DIR timeout {timeout_s} claude -p --dangerously-skip-permissions --output-format json --model {model}"]
brief_via = "stdin"
output = "claude-json"
timeout_secs = 1800

[launches.remote]
host = "remote-host"
remote_workdir = "/tmp/cai-review/{order_id}"
prepare_argv = ["ssh", "{host}", "mkdir -p {remote_workdir}"]
bundle_argv = ["git", "-C", "{workdir}", "bundle", "create", "{bundle_file}", "HEAD"]
copy_argv = ["scp", "{bundle_file}", "{host}:{remote_workdir}/snapshot.bundle"]
unpack_argv = ["ssh", "{host}", "git clone {remote_workdir}/snapshot.bundle {remote_workdir}/repo"]
fetch_argv = ["scp", "{host}:{remote_workdir}/repo/verdict.json", "{workdir}/verdict.json"]
cleanup_argv = ["ssh", "{host}", "rm -rf {remote_workdir}"]

[usage]
tokens = "usage.input_tokens / usage.output_tokens when the harness reports them"
cost = "total_cost_usd when the harness reports it"

[output]
flag = "--output-format json"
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
}

fn metered_single_offer_fixture(
    dir: &Path,
    harness_script: &str,
) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let v = dir.join("v");
    let a = dir.join("a");
    let p = dir.join("p/kinds");
    let cards = dir.join("h/cards");
    let bin = dir.join("bin");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&cards).unwrap();
    fs::create_dir_all(&bin).unwrap();

    write_exe(&bin.join("stubbin"), harness_script);
    fs::write(
        cards.join("stub.toml"),
        minimal_card("stub", "stubbin", "stub-run", Some("mk1")),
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
protected_reserve = 20.0
[pools.observer]
kind = "agy-usage"
group = "G1"
argv = ["printf", "%b", "G1\tW\t80%\t2099-01-01T00:00:00Z\n"]
"#,
    )
    .unwrap();
    fs::write(dir.join("p/order.toml"), "account_order = [\"acc1\"]\n").unwrap();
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
    (v, a, dir.join("p"), cards, bin)
}

#[test]
fn defect1_sigterm_and_sigint_mid_gate_stop_gate_release_slot_and_journal() {
    for (sig_name, sig_flag) in [("SIGTERM", "-TERM"), ("SIGINT", "-INT")] {
        let dir = tempfile::tempdir().unwrap();
        let script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}'\n";
        let (v, a, p, cards, bin) = metered_single_offer_fixture(dir.path(), script);
        let state = dir.path().join("state");
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let brief = dir.path().join("brief.txt");
        fs::write(&brief, "do work").unwrap();
        let runs = dir.path().join("runs.jsonl");
        let gate_pids = dir.path().join("gate.pids");

        // Gate spawns a child in its own process group, records both PIDs, and sleeps 30s.
        let gate_cmd = format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & child=$!; printf '%s %s\\n' \"$$\" \"$child\" > {}; wait",
            gate_pids.display()
        );

        let child = Command::new(CAI_BIN)
            .env("CAI_PATH", &bin)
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
                "rote",
                "--brief",
                brief.to_str().unwrap(),
                "--gate",
                &gate_cmd,
                "--gate-timeout",
                "30",
                "--dir",
                work.to_str().unwrap(),
                "--runs",
                runs.to_str().unwrap(),
                "--order-id",
                "o-midgate",
                "--timeout",
                "30",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let cai_pid = child.id();
        let mut guard = ChildCleanup::new(child);

        let txt = wait_for_file(&gate_pids, PATIENCE);
        let mut parts = txt.split_whitespace();
        let gate_pid: u32 = parts.next().unwrap().parse().unwrap();
        let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
        guard.track_pgid(gate_pid);

        assert!(is_pid_live(gate_pid), "{sig_name}: gate should be alive");
        assert!(
            is_pid_live(grandchild_pid),
            "{sig_name}: gate grandchild should be alive"
        );

        let started = Instant::now();
        send_sig(cai_pid, sig_flag);

        let status = guard.wait_exit(PATIENCE).unwrap_or_else(|| {
            panic!("{sig_name}: cai hung during gate instead of exiting promptly")
        });
        assert!(
            !status.success(),
            "{sig_name}: cai must exit non-zero when interrupted mid-gate"
        );
        assert!(
            started.elapsed() < PATIENCE,
            "{sig_name}: took too long to stop gate: {:?}",
            started.elapsed()
        );
        assert!(
            !is_pgid_live(gate_pid),
            "{sig_name}: gate process group {gate_pid} outlived cai"
        );
        assert!(
            !is_pid_live(grandchild_pid),
            "{sig_name}: gate grandchild {grandchild_pid} outlived cai"
        );

        // Reservation must be released and pool marked unknown.
        let slots: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("slots.json")).unwrap()).unwrap();
        assert!(
            slots["reservations"].as_array().unwrap().is_empty(),
            "{sig_name}: reservation still held after gate interruption: {slots}"
        );
        let cache: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
                .unwrap();
        assert_eq!(
            cache["entries"]["acc1/g1"]["status"].as_str(),
            Some("error"),
            "{sig_name}: pool not marked unknown on gate interruption: {cache}"
        );

        // Journal must contain a completed killed_by_signal record.
        let raw = fs::read_to_string(&runs).unwrap();
        let rows: Vec<serde_json::Value> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            rows.iter().any(|r| {
                r["inflight"] != true && r["error"]["kind"].as_str() == Some("killed_by_signal")
            }),
            "{sig_name}: journal missing killed_by_signal line: {rows:?}"
        );
    }
}

#[test]
fn defect1_harness_sigterm_journals_killed_by_signal() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("harness.pid");
    let script = format!(
        "#!/usr/bin/env bash\nprintf '%s\\n' \"$$\" > {}\nsleep 30\n",
        pid_file.display()
    );
    let (v, a, p, cards, bin) = metered_single_offer_fixture(dir.path(), &script);
    let state = dir.path().join("state");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let child = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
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
            "rote",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-term-harness",
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);
    let hpid: u32 = wait_for_file(&pid_file, PATIENCE).trim().parse().unwrap();
    guard.track_pgid(hpid);

    send_sig(cai_pid, "-TERM");
    let status = guard.wait_exit(PATIENCE).expect("cai hung");
    assert!(!status.success());

    let raw = fs::read_to_string(&runs).unwrap();
    let rows: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.iter().any(|r| {
            r["inflight"] != true && r["error"]["kind"].as_str() == Some("killed_by_signal")
        }),
        "expected killed_by_signal in runs.jsonl: {rows:?}"
    );
}

#[test]
fn defect2_sigkill_mid_run_after_start_failed_is_counted_once_in_report() {
    // Candidate 1 has a launcher that cannot be executed -> start_failed (attempt 1, rewound).
    // Candidate 2 starts and sleeps -> SIGKILL cai mid-run -> leaves inflight:true (attempt 1).
    // `cai result report` MUST count candidate 2's attempt ONCE (not drop it due to candidate 1's start_failed).
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    let cards = dir.path().join("h/cards");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&cards).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let pid_file = dir.path().join("cand2.pid");
    write_exe(
        &bin.join("cand2bin"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$$\" > {}\nsleep 30\n",
            pid_file.display()
        ),
    );
    write_exe(&bin.join("cand1bin"), "#!/nonexistent/interpreter\n");
    fs::write(
        cards.join("cand1.toml"),
        minimal_card("cand1", "cand1bin", "cand1-run", Some("mk1")),
    )
    .unwrap();
    fs::write(
        cards.join("cand2.toml"),
        minimal_card("cand2", "cand2bin", "cand2-run", Some("mk2")),
    )
    .unwrap();
    fs::write(
        v.join("vend.toml"),
        r#"
title = "V"
[[access]]
id = "a1"
harness = "cand1"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["cand1bin", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "a2"
harness = "cand2"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["cand2bin", "--model", "{model}"]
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
        dir.path().join("p/order.toml"),
        "account_order = [\"acc1\"]\n",
    )
    .unwrap();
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
[[tiers.candidates]]
account = "acc1"
model = "m2"
"#,
    )
    .unwrap();

    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let child = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", p.parent().unwrap().to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "rote",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-sf-kill",
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);

    let hpid: u32 = wait_for_file(&pid_file, PATIENCE).trim().parse().unwrap();
    guard.track_pgid(hpid);

    send_sig(cai_pid, "-KILL");
    let _ = guard.wait_exit(PATIENCE);
    // Wait briefly for PDEATHSIG to kill cand2bin.
    wait_until(PATIENCE, || !is_pid_live(hpid));

    // Check report: acc1/m2/a2 MUST appear with 1 attempt, acc1/m1/a1 must NOT appear.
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
    assert!(report.status.success());
    let text = String::from_utf8_lossy(&report.stdout);
    assert!(
        text.contains("acc1/m2/a2"),
        "killed candidate 2 attempt was silently dropped from report!\n{text}\njournal:\n{}",
        fs::read_to_string(&runs).unwrap_or_default()
    );
    assert!(
        !text.contains("acc1/m1/a1"),
        "start_failed candidate 1 must not be counted in report:\n{text}"
    );
}

#[test]
fn a_candidate_without_its_launcher_is_passed_over_and_the_next_runs() {
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    let cards = dir.path().join("h/cards");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&cards).unwrap();
    fs::create_dir_all(&bin).unwrap();

    // cand1 missing; cand2 runnable and passes gate.
    write_exe(
        &bin.join("cand2bin"),
        "#!/usr/bin/env bash\ncat > /dev/null\ntouch passed.txt\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}'\n",
    );
    fs::write(
        cards.join("cand1.toml"),
        minimal_card("cand1", "cand1bin", "cand1-run", Some("mk1")),
    )
    .unwrap();
    fs::write(
        cards.join("cand2.toml"),
        minimal_card("cand2", "cand2bin", "cand2-run", Some("mk2")),
    )
    .unwrap();
    fs::write(
        v.join("vend.toml"),
        r#"
title = "V"
[[access]]
id = "a1"
harness = "cand1"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["cand1bin", "--model", "{model}"]
brief_via = "stdin"
[[access]]
id = "a2"
harness = "cand2"
path = "h"
output = "claude-json"
lanes = 1
timeout_secs = 1800
argv = ["cand2bin", "--model", "{model}"]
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
        dir.path().join("p/order.toml"),
        "account_order = [\"acc1\"]\n",
    )
    .unwrap();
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
[[tiers.candidates]]
account = "acc1"
model = "m2"
"#,
    )
    .unwrap();

    let state = dir.path().join("state");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let out = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", p.parent().unwrap().to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "rote",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "test -f passed.txt",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-stepup-sf",
            "--timeout",
            "15",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "order should move to candidate 2 and pass; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&runs).unwrap();
    let rows: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.iter().all(|r| r["offer"] != "acc1/m1/a1"),
        "what was never started leaves no line: {rows:?}"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("passed over: acc1/m1: its launcher cand1bin is not installed"),
        "{said}"
    );
    assert!(
        rows.iter()
            .any(|r| r["offer"] == "acc1/m2/a2" && r["pass"] == true && r["attempt"] == 1),
        "expected cand2 to win as attempt 1: {rows:?}"
    );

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
        !text.contains("acc1/m1/a1"),
        "cand1 must be excluded: {text}"
    );
    assert!(text.contains("acc1/m2/a2"), "cand2 must appear: {text}");
}

#[test]
fn defect5_remote_transport_executes_shipped_claude_remote_card_with_stub_ssh_scp() {
    // Runs the shipped `claude-remote` card (as a fixture copy) with stub `ssh` and `scp`
    // against a real local git repository and a simulated remote filesystem.
    // Proves:
    //  1. remote_workdir is created BEFORE `scp` copies the bundle (copy fails if parent missing).
    //  2. remote harness runs inside `{remote_workdir}/repo` (NOT local `{workdir}`).
    //  3. `verdict.json` written on remote is fetched back to local `{workdir}/verdict.json`.
    //  4. remote workdir and local bundle file are cleaned up on BOTH success AND SIGTERM.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let remote_root = dir.path().join("remote-fs");
    fs::create_dir_all(&remote_root).unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let cards = dir.path().join("h/cards");
    fs::create_dir_all(&cards).unwrap();
    fs::write(cards.join("claude-remote.toml"), remote_card_toml()).unwrap();
    let log = dir.path().join("transport.log");

    // Fake `claude` binary invoked by stub `ssh` inside remote repo:
    // verifies cwd is inside remote-fs (NOT local workdir), reads stdin, writes verdict.json.
    write_exe(
        &bin.join("claude"),
        &format!(
            r#"#!/usr/bin/env bash
brief="$(cat)"
pwd_now="$(pwd)"
printf 'claude cwd=%s claude_config=%s brief=%s\n' "$pwd_now" "${{CLAUDE_CONFIG_DIR:-UNSET}}" "$brief" >> "{log}"
case "$pwd_now" in
  "{remote}"*) ;;
  *) echo "WRONG CWD: $pwd_now" >&2; exit 77 ;;
esac
printf '{{"verdict":"LAND","from":"remote"}}\n' > verdict.json
printf '%s\n' '{{"result":"ok","usage":{{"input_tokens":5,"output_tokens":3}}}}'
"#,
            log = log.display(),
            remote = remote_root.display(),
        ),
    );

    // Stub `ssh`: translates `/tmp/cai-review/` paths to `$remote_root/cai-review/` and runs command.
    write_exe(
        &bin.join("ssh"),
        &format!(
            r#"#!/usr/bin/env bash
host="$1"; shift
cmd="$*"
printf 'ssh %s :: %s\n' "$host" "$cmd" >> "{log}"
mapped="${{cmd//\/tmp\/cai-review/{remote}/cai-review}}"
exec env PATH="{bin}:$PATH" sh -c "$mapped"
"#,
            log = log.display(),
            remote = remote_root.display(),
            bin = bin.display(),
        ),
    );

    // Stub `scp`: handles `local -> host:remote` and `host:remote -> local`.
    // Crucially, FAILS if destination parent directory does not exist yet!
    write_exe(
        &bin.join("scp"),
        &format!(
            r#"#!/usr/bin/env bash
src="$1"; dst="$2"
printf 'scp %s -> %s\n' "$src" "$dst" >> "{log}"
map_path() {{
  local p="$1"
  p="${{p#*:}}"
  printf '%s' "${{p//\/tmp\/cai-review/{remote}/cai-review}}"
}}
s="$(map_path "$src")"
d="$(map_path "$dst")"
parent="$(dirname "$d")"
if [ ! -d "$parent" ]; then
  echo "scp error: remote directory missing: $parent" >&2
  exit 1
fi
dd if="$s" of="$d" bs=65536 status=none
"#,
            log = log.display(),
            remote = remote_root.display(),
        ),
    );

    // Real git repo in `work` so `git -C {workdir} bundle create ... HEAD` actually works!
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let git_ok = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&work)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git_ok(&["init", "-q"]);
    fs::write(work.join("hello.txt"), "hi\n").unwrap();
    git_ok(&["add", "hello.txt"]);
    git_ok(&["commit", "-q", "-m", "init", "--no-gpg-sign"]);

    // Minimal catalog using ONLY `example-claude-second` with the shipped `claude-remote` card.
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::copy(root.join("v/anthropic.toml"), v.join("anthropic.toml")).unwrap();
    let nb_acc = fs::read_to_string(root.join("a/example-claude-second.toml")).unwrap();
    fs::write(
        a.join("example-claude-second.toml"),
        nb_acc.replace(
            "protected_reserve = 25.0",
            "protected_reserve = 0.0\nunmetered = true",
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join("p/order.toml"),
        "account_order = [\"example-claude-second\"]\n",
    )
    .unwrap();
    fs::write(
        p.join("review.toml"),
        r#"
kind = "review"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "example-claude-second"
model = "sonnet"
"#,
    )
    .unwrap();

    let state = dir.path().join("state");
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "review this repo").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let out = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .env("CLAUDE_CONFIG_DIR", "/should/be/unset")
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", dir.path().join("p").to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "review",
            "--not-maker",
            "google",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "grep -q LAND verdict.json",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-remote-1",
            "--timeout",
            "20",
        ])
        .output()
        .unwrap();

    let tlog = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        out.status.success(),
        "remote run failed! stderr={}\ntransport log:\n{tlog}\njournal:\n{}",
        String::from_utf8_lossy(&out.stderr),
        fs::read_to_string(&runs).unwrap_or_default()
    );
    assert!(
        work.join("verdict.json").exists(),
        "verdict.json was not fetched back to local workdir"
    );
    assert!(
        !work.join("cai-snapshot-o-remote-1.bundle").exists(),
        "local bundle file was not cleaned up"
    );
    assert!(
        !remote_root.join("cai-review/o-remote-1").exists(),
        "remote workdir was not cleaned up"
    );
    assert!(
        tlog.contains("claude_config=UNSET"),
        "CLAUDE_CONFIG_DIR was not unset on remote claude: {tlog}"
    );

    // Part 2: SIGTERM mid-remote-run must STILL clean up remote workdir and local bundle!
    let remote_pid_file = dir.path().join("remote-claude.pid");
    write_exe(
        &bin.join("claude"),
        &format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$$\" > {}\nsleep 30\n",
            remote_pid_file.display()
        ),
    );
    let runs2 = dir.path().join("runs2.jsonl");
    let child = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", dir.path().join("p").to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "review",
            "--not-maker",
            "google",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs2.to_str().unwrap(),
            "--order-id",
            "o-remote-term",
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);
    let rpid: u32 = wait_for_file(&remote_pid_file, PATIENCE)
        .trim()
        .parse()
        .unwrap();
    guard.track_pgid(rpid);

    send_sig(cai_pid, "-TERM");
    let st = guard
        .wait_exit(PATIENCE)
        .expect("cai hung on SIGTERM during remote run");
    assert!(!st.success());
    assert!(
        !work.join("cai-snapshot-o-remote-term.bundle").exists(),
        "local bundle was not cleaned up after SIGTERM"
    );
    assert!(
        !remote_root.join("cai-review/o-remote-term").exists(),
        "remote workdir was not cleaned up after SIGTERM"
    );
    let _ = now_secs();
}

#[test]
fn defect4_e2e_not_maker_longcat_runs_modelscope_provider_never_longcat() {
    // End-to-end reproduction of Review-2 Defect 4:
    // Using the real `v/modelscope.toml`, `v/longcat.toml`, two free accounts and the embedded `claude-free` card, running with `--not-maker longcat`
    // MUST invoke `claude-free --provider modelscope` and NEVER `--provider longcat`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&bin).unwrap();

    fs::copy(root.join("v/modelscope.toml"), v.join("modelscope.toml")).unwrap();
    fs::copy(root.join("v/longcat.toml"), v.join("longcat.toml")).unwrap();
    fs::write(
        a.join("example-free-b.toml"),
        r#"
title = "Free modelscope"
vendor = "modelscope"
form = "free"
zones = ["public"]
enabled_access = ["claude-free-modelscope"]
[[pools]]
id = "example-free-b/daily"
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
lanes = 1
"#,
    )
    .unwrap();
    fs::write(
        a.join("example-free-c.toml"),
        r#"
title = "Free longcat"
vendor = "longcat"
form = "free"
zones = ["public"]
enabled_access = ["claude-free-longcat"]
[[pools]]
id = "example-free-c/daily"
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
lanes = 1
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("p/order.toml"),
        "account_order = [\"example-free-c\", \"example-free-b\"]\n",
    )
    .unwrap();
    fs::write(
        p.join("agentic-coding.toml"),
        r#"
kind = "agentic-coding"
default_tier = "fast"
[[tiers]]
id = "fast"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "example-free-c"
model = "LongCat-2.5"
[[tiers.candidates]]
account = "example-free-b"
model = "deepseek-ai/DeepSeek-V4.1-Flash-1017"
"#,
    )
    .unwrap();

    let argv_log = dir.path().join("claude-free.argv");
    write_exe(
        &bin.join("claude-free"),
        &format!(
            "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s\\n' \"$*\" > {}\nprintf '%s' '{{\"result\":\"ok\",\"usage\":{{\"input_tokens\":2,\"output_tokens\":1}}}}'\n",
            argv_log.display()
        ),
    );

    let state = dir.path().join("state");
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "review").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let out = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", dir.path().join("p").to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "agentic-coding",
            "--not-maker",
            "longcat",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-ms-review",
            "--timeout",
            "15",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "reviewer order failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let invoked = fs::read_to_string(&argv_log).unwrap();
    assert!(
        invoked.contains("--provider modelscope") && !invoked.contains("--provider longcat"),
        "expected --provider modelscope, got: {invoked}"
    );
}

#[test]
fn defect1_sigterm_during_remote_staging_stops_promptly_cleans_up_and_journals() {
    // Runs the shipped `claude-remote` card (as a fixture copy) with stub `ssh`/`scp` where `scp`
    // records its PID and hangs during `copy_argv`. SIGTERM must interrupt staging promptly
    // (< 5s, not 300s), kill the scp process group, clean up local bundle and remote staging
    // dir, release the reservation, mark the pool unknown, and journal `killed_by_signal`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let remote_root = dir.path().join("remote-fs");
    fs::create_dir_all(&remote_root).unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let cards = dir.path().join("h/cards");
    fs::create_dir_all(&cards).unwrap();
    fs::write(cards.join("claude-remote.toml"), remote_card_toml()).unwrap();
    let scp_pid_file = dir.path().join("scp.pid");

    write_exe(
        &bin.join("ssh"),
        &format!(
            r#"#!/usr/bin/env bash
host="$1"; shift
cmd="$*"
mapped="${{cmd//\/tmp\/cai-review/{remote}/cai-review}}"
exec env PATH="{bin}:$PATH" sh -c "$mapped"
"#,
            remote = remote_root.display(),
            bin = bin.display(),
        ),
    );
    write_exe(
        &bin.join("scp"),
        &format!(
            r#"#!/usr/bin/env bash
sleep 30 </dev/null >/dev/null 2>&1 &
printf '%s %s\n' "$$" "$!" > "{pid_file}"
wait
"#,
            pid_file = scp_pid_file.display(),
        ),
    );

    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let git_ok = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&work)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git_ok(&["init", "-q"]);
    fs::write(work.join("hello.txt"), "hi\n").unwrap();
    git_ok(&["add", "hello.txt"]);
    git_ok(&["commit", "-q", "-m", "init", "--no-gpg-sign"]);

    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::copy(root.join("v/anthropic.toml"), v.join("anthropic.toml")).unwrap();
    fs::write(
        a.join("example-claude-second.toml"),
        r#"
title = "Claude Second"
vendor = "anthropic"
form = "subscription"
zones = ["public", "private"]
enabled_access = ["claude-remote-ssh"]
[[pools]]
id = "example-claude-second/plan"
quota_groups = ["claude"]
unit = "percent"
capacity = 100.0
protected_reserve = 20.0
[pools.observer]
kind = "agy-usage"
group = "G1"
argv = ["printf", "%b", "G1\tW\t80%\t2099-01-01T00:00:00Z\n"]
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("p/order.toml"),
        "account_order = [\"example-claude-second\"]\n",
    )
    .unwrap();
    fs::write(
        p.join("review.toml"),
        r#"
kind = "review"
default_tier = "standard"
[[tiers]]
id = "standard"
[tiers.settings]
tools = true
[[tiers.candidates]]
account = "example-claude-second"
model = "sonnet"
"#,
    )
    .unwrap();

    let state = dir.path().join("state");
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "review this repo").unwrap();
    let runs = dir.path().join("runs.jsonl");

    let child = Command::new(CAI_BIN)
        .env("CAI_PATH", &bin)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", dir.path().join("p").to_str().unwrap()])
        .args(["--harnesses-dir", cards.to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args([
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
            "--kind",
            "review",
            "--not-maker",
            "google",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-staging-term",
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);

    let txt = wait_for_file(&scp_pid_file, PATIENCE);
    let mut parts = txt.split_whitespace();
    let scp_pid: u32 = parts.next().unwrap().parse().unwrap();
    let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
    guard.track_pgid(scp_pid);

    assert!(is_pid_live(scp_pid), "scp should be alive");
    assert!(
        is_pid_live(grandchild_pid),
        "scp grandchild should be alive"
    );

    let started = Instant::now();
    send_sig(cai_pid, "-TERM");

    let status = guard
        .wait_exit(PATIENCE)
        .expect("cai hung during remote staging instead of exiting promptly");
    assert!(!status.success(), "cai must exit non-zero on SIGTERM");
    assert!(
        started.elapsed() < PATIENCE,
        "took too long to stop remote staging: {:?}",
        started.elapsed()
    );
    assert!(
        !is_pgid_live(scp_pid),
        "scp process group {scp_pid} outlived cai"
    );
    assert!(
        !is_pid_live(grandchild_pid),
        "scp grandchild {grandchild_pid} outlived cai"
    );
    assert!(
        !work.join("cai-snapshot-o-staging-term.bundle").exists(),
        "local bundle was not cleaned up after SIGTERM during staging"
    );
    assert!(
        !remote_root.join("cai-review/o-staging-term").exists(),
        "remote workdir was not cleaned up after SIGTERM during staging"
    );

    let slots: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("slots.json")).unwrap()).unwrap();
    assert!(
        slots["reservations"].as_array().unwrap().is_empty(),
        "reservation still held after staging interruption: {slots}"
    );
    let cache: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
            .unwrap();
    assert_eq!(
        cache["entries"]["example-claude-second/plan"]["status"].as_str(),
        Some("error"),
        "pool not marked unknown on staging interruption: {cache}"
    );

    let raw = fs::read_to_string(&runs).unwrap();
    let rows: Vec<serde_json::Value> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        rows.iter().any(|r| {
            r["inflight"] != true && r["error"]["kind"].as_str() == Some("killed_by_signal")
        }),
        "journal missing killed_by_signal line: {rows:?}"
    );
}
