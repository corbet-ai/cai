use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a test waits for another process. It is below the 60 s the stand-ins sleep, so a
/// signal that was not forwarded still fails the test.
const PATIENCE: Duration = Duration::from_secs(45);
const CAI_BIN: &str = env!("CARGO_BIN_EXE_cai");

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_pid_live(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rparen) = stat.rfind(')') else {
        return false;
    };
    let Some(state) = stat
        .get(rparen + 2..)
        .and_then(|s| s.split_ascii_whitespace().next())
        .and_then(|s| s.chars().next())
    else {
        return false;
    };
    !matches!(state, 'Z' | 'X' | 'x')
}

fn is_pgid_live(pgid: u32) -> bool {
    cai::s::is_pgid_alive(pgid)
}

fn send_signal(sig: &str, pid: u32) {
    let status = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill {sig} {pid} failed");
}

struct ChildCleanup {
    child: Option<Child>,
    pgids: Vec<u32>,
}

impl ChildCleanup {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            pgids: Vec::new(),
        }
    }

    fn track_pgid(&mut self, pgid: u32) {
        if pgid > 1 {
            self.pgids.push(pgid);
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                self.child = None;
                return Some(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for ChildCleanup {
    fn drop(&mut self) {
        for &pgid in &self.pgids {
            let _ = Command::new("sh")
                .args(["-c", &format!("kill -KILL -{pgid} 2>/dev/null || true")])
                .status();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `cai job climb` starts workers from cards only: one that runs the access' own command.
fn write_card(dir: &Path, harness_argv_toml: &str) {
    let mut argv: Vec<String> = serde_json::from_str(harness_argv_toml).unwrap();
    let launcher = argv[0].clone();
    argv.push("{model}".into());
    let argv = serde_json::to_string(&argv).unwrap();
    let mut card = format!(
        "harness = \"stub\"\nbinary = \"{launcher}\"\nlauncher = \"{launcher}\"\n\
         environment = []\n\
         [[launches]]\nid = \"a1\"\nargv = {argv}\nbrief_via = \"stdin\"\n\
         output = \"claude-json\"\ntimeout_secs = 1800\n"
    );
    let texts =
        "version headless model_flag list_models permissions_flag login quota_reading notes";
    let output = "flag final_text input_tokens output_tokens cache_tokens cost duration error_kind";
    let table = |card: &mut String, name: &str, keys: &str| {
        card.push_str(&format!("[{name}]\n"));
        for key in keys.split(' ') {
            card.push_str(&format!("{key} = \"unverified\"\n"));
        }
    };
    let top: String = texts
        .split(' ')
        .map(|k| format!("{k} = \"stub\"\n"))
        .collect();
    card.insert_str(0, &top);
    table(&mut card, "usage", "tokens");
    table(&mut card, "output", output);
    table(&mut card, "exit_codes", "headless_run");
    table(&mut card, "origin", &format!("binary environment {texts}"));
    table(&mut card, "origin.output", output);
    table(&mut card, "origin.exit_codes", "headless_run");
    fs::create_dir_all(dir.join("cards")).unwrap();
    fs::write(dir.join("cards/stub.toml"), card).unwrap();
}

fn write_catalog(
    dir: &Path,
    harness_argv_toml: &str,
    observer_left: f64,
) -> (PathBuf, PathBuf, PathBuf) {
    let v = dir.join("v");
    let a = dir.join("a");
    let p = dir.join("p/kinds");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();

    fs::write(
        v.join("vend.toml"),
        format!(
            r#"
title = "V"
[[access]]
id = "a1"
path = "h"
harness = "stub"
output = "claude-json"
timeout_secs = 1800
argv = {harness_argv_toml}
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

    write_card(dir, harness_argv_toml);

    let obs_cmd = format!(r#"["printf", "%b", "G1\tW\t{observer_left}%\t2030-12-27T00:00:00Z\n"]"#);
    fs::write(
        a.join("acc1.toml"),
        format!(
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
protected_reserve = 25.0
max_age_secs = 900
[pools.observer]
kind = "agy-usage"
group = "G1"
argv = {obs_cmd}
"#
        ),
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

    (v, a, dir.join("p"))
}

fn seed_cache(state: &Path, pool: &str, left: f64) {
    fs::create_dir_all(state).unwrap();
    let cache = serde_json::json!({
        "schema_version": 2,
        "entries": {
            pool: {
                "seq": 1,
                "observed_epoch": now_secs(),
                "source": "agy-usage",
                "status": "ok",
                "windows": [{"left": left}]
            }
        }
    });
    fs::write(
        state.join("observe-cache.json"),
        serde_json::to_string_pretty(&cache).unwrap(),
    )
    .unwrap();
}

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {}", path.display());
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    pred()
}

#[test]
fn b1_cli_release_settles_unknown_hides_id_and_forbids_live_holder_release() {
    let dir = tempfile::tempdir().unwrap();
    let (v, a, p) = write_catalog(dir.path(), r#"["true"]"#, 26.0);
    let state = dir.path().join("state");
    seed_cache(&state, "acc1/g1", 26.0);

    let my_pid = std::process::id().to_string();

    // Take 1 unit (26 left, 25 reserve -> exactly 1 spendable).
    let take1 = Command::new(CAI_BIN)
        .args([
            "--vendors",
            v.to_str().unwrap(),
            "--accounts",
            a.to_str().unwrap(),
            "--profiles",
            p.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "quota",
            "take",
            "--pool",
            "acc1/g1",
            "--units",
            "1",
            "--holder",
            "cai-run:a1",
            "--pid",
            &my_pid,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        take1.status.success(),
        "take1 failed: {}",
        String::from_utf8_lossy(&take1.stderr)
    );
    let res1: serde_json::Value = serde_json::from_slice(&take1.stdout).unwrap();
    let id1 = res1["id"].as_str().unwrap().to_owned();

    // `slot list` (both json and table) MUST NOT reveal the reservation id.
    let list_json = Command::new(CAI_BIN)
        .args([
            "--state-dir",
            state.to_str().unwrap(),
            "quota",
            "list",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_json.status.success());
    let list_json_str = String::from_utf8_lossy(&list_json.stdout);
    assert!(
        !list_json_str.contains(&id1),
        "slot list --json leaked reservation id {id1}: {list_json_str}"
    );
    let list_table = Command::new(CAI_BIN)
        .args(["--state-dir", state.to_str().unwrap(), "quota", "list"])
        .output()
        .unwrap();
    assert!(list_table.status.success());
    let list_table_str = String::from_utf8_lossy(&list_table.stdout);
    assert!(
        !list_table_str.contains(&id1),
        "slot list table leaked reservation id {id1}: {list_table_str}"
    );

    // Releasing a LIVE holder by --pool/--holder MUST be refused and leave the slot intact.
    let rel_live_holder = Command::new(CAI_BIN)
        .args([
            "--state-dir",
            state.to_str().unwrap(),
            "quota",
            "release",
            "--pool",
            "acc1/g1",
            "--holder",
            "cai-run:a1",
        ])
        .output()
        .unwrap();
    assert!(
        !rel_live_holder.status.success(),
        "releasing a live holder by --pool/--holder must fail; stdout={} stderr={}",
        String::from_utf8_lossy(&rel_live_holder.stdout),
        String::from_utf8_lossy(&rel_live_holder.stderr),
    );
    let rows_still: serde_json::Value = serde_json::from_slice(
        &Command::new(CAI_BIN)
            .args([
                "--state-dir",
                state.to_str().unwrap(),
                "quota",
                "list",
                "--json",
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(rows_still.as_array().unwrap().len(), 1);

    // Explicit release by --id MUST settle (mark acc1/g1 unknown in observe-cache.json, bump seq)
    // BEFORE removing the reservation.
    let rel_id = Command::new(CAI_BIN)
        .args([
            "--state-dir",
            state.to_str().unwrap(),
            "quota",
            "release",
            "--id",
            &id1,
        ])
        .output()
        .unwrap();
    assert!(
        rel_id.status.success(),
        "release --id failed: {}",
        String::from_utf8_lossy(&rel_id.stderr)
    );

    let cache_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
            .unwrap();
    assert!(
        cache_after["entries"]["acc1/g1"]["seq"].as_u64().unwrap() >= 2,
        "explicit release must advance cache seq: {cache_after}"
    );
    assert_eq!(
        cache_after["entries"]["acc1/g1"]["status"].as_str(),
        Some("error"),
        "explicit release must mark pool unknown: {cache_after}"
    );

    // Second take WITHOUT a fresh observation MUST be refused (no H3 double-spend).
    let take2 = Command::new(CAI_BIN)
        .args([
            "--vendors",
            v.to_str().unwrap(),
            "--accounts",
            a.to_str().unwrap(),
            "--profiles",
            p.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "quota",
            "take",
            "--pool",
            "acc1/g1",
            "--units",
            "1",
            "--holder",
            "second-taker",
            "--pid",
            &my_pid,
        ])
        .output()
        .unwrap();
    assert!(
        !take2.status.success(),
        "second take after explicit release must be refused until refreshed; stdout={}",
        String::from_utf8_lossy(&take2.stdout)
    );
}

#[test]
fn b2_sigterm_and_sigint_forward_to_harness_group_wait_and_settle_unknown() {
    for (sig_name, sig_flag) in [("SIGTERM", "-TERM"), ("SIGINT", "-INT")] {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("harness.pids");
        let brief = dir.path().join("brief.txt");
        fs::write(&brief, "work").unwrap();

        // Harness spawns a child in its own process group, writes "<harness_pid> <grandchild_pid>",
        // and waits. Both must die before cai exits on SIGTERM/SIGINT.
        let script = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 &\nchild=$!\nprintf '%s %s\\n' \"$$\" \"$child\" > {}\nwait\n",
            pid_file.display()
        );
        let argv_toml = serde_json::to_string(&vec!["sh", "-c", &script]).unwrap();
        let (v, a, p) = write_catalog(dir.path(), &argv_toml, 26.0);
        let state = dir.path().join("state");

        let child = Command::new(CAI_BIN)
            .args([
                "--vendors",
                v.to_str().unwrap(),
                "--accounts",
                a.to_str().unwrap(),
                "--profiles",
                p.to_str().unwrap(),
                "--state-dir",
                state.to_str().unwrap(),
                "--harnesses-dir",
                dir.path().join("cards").to_str().unwrap(),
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
                dir.path().to_str().unwrap(),
                "--runs",
                dir.path().join("runs.jsonl").to_str().unwrap(),
                "--timeout",
                "30",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let cai_pid = child.id();
        let mut guard = ChildCleanup::new(child);

        let pids_txt = wait_for_file(&pid_file, PATIENCE);
        let mut parts = pids_txt.split_whitespace();
        let harness_pid: u32 = parts.next().unwrap().parse().unwrap();
        let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
        guard.track_pgid(harness_pid);

        // Wait until slots.json records harness_pgid.
        let saw_pgid = wait_until(PATIENCE, || {
            let Ok(txt) = fs::read_to_string(state.join("slots.json")) else {
                return false;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
                return false;
            };
            v["reservations"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|r| r["harness_pgid"].as_u64())
                == Some(u64::from(harness_pid))
        });
        assert!(
            saw_pgid,
            "{sig_name}: reservation must record harness_pgid={harness_pid} in slots.json"
        );

        assert!(is_pid_live(harness_pid));
        assert!(is_pid_live(grandchild_pid));

        send_signal(sig_flag, cai_pid);

        let status = guard
            .wait_exit(PATIENCE)
            .unwrap_or_else(|| panic!("{sig_name}: cai did not exit in time"));
        assert!(!status.success(), "{sig_name}: cai must exit non-zero");

        // By the time cai has exited, BOTH harness and its grandchild group MUST be gone.
        assert!(
            !is_pgid_live(harness_pid),
            "{sig_name}: harness process group {harness_pid} outlived cai!"
        );
        assert!(
            !is_pid_live(grandchild_pid),
            "{sig_name}: grandchild {grandchild_pid} outlived cai!"
        );

        // Pool must be marked unknown and reservation removed.
        let cache: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
                .unwrap();
        assert_eq!(
            cache["entries"]["acc1/g1"]["status"].as_str(),
            Some("error"),
            "{sig_name}: interrupted run must settle pool unknown: {cache}"
        );
        let slots: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("slots.json")).unwrap()).unwrap();
        assert!(
            slots["reservations"].as_array().unwrap().is_empty(),
            "{sig_name}: reservation should be cleared after harness died and pool marked unknown"
        );
    }
}

#[test]
fn b2_sigkill_kills_harness_via_pdeathsig_and_keeps_reservation_while_group_lives() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("harness.pids");
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();

    // Harness forks a grandchild in the same process group, writes "<harness_pid> <grandchild_pid>",
    // and sleeps. When cai is SIGKILLed:
    // 1. Direct harness dies via PR_SET_PDEATHSIG.
    // 2. While the grandchild in harness_pgid still lives, the reservation MUST NOT be reaped,
    //    so a fresh observe + take on acc1/g1 (left=26, reserve=25) MUST still be refused!
    // 3. Once the grandchild dies, neither cai nor any process in harness_pgid lives, so the
    //    reservation is reaped and acc1/g1 is marked unknown.
    let script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 &\nchild=$!\nprintf '%s %s\\n' \"$$\" \"$child\" > {}\nwait\n",
        pid_file.display()
    );
    let argv_toml = serde_json::to_string(&vec!["sh", "-c", &script]).unwrap();
    let (v, a, p) = write_catalog(dir.path(), &argv_toml, 26.0);
    let state = dir.path().join("state");

    let child = Command::new(CAI_BIN)
        .args([
            "--vendors",
            v.to_str().unwrap(),
            "--accounts",
            a.to_str().unwrap(),
            "--profiles",
            p.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--harnesses-dir",
            dir.path().join("cards").to_str().unwrap(),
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
            dir.path().to_str().unwrap(),
            "--runs",
            dir.path().join("runs.jsonl").to_str().unwrap(),
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);

    let pids_txt = wait_for_file(&pid_file, PATIENCE);
    let mut parts = pids_txt.split_whitespace();
    let harness_pid: u32 = parts.next().unwrap().parse().unwrap();
    let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
    guard.track_pgid(harness_pid);

    let saw_pgid = wait_until(PATIENCE, || {
        let Ok(txt) = fs::read_to_string(state.join("slots.json")) else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
            return false;
        };
        v["reservations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|r| r["harness_pgid"].as_u64())
            == Some(u64::from(harness_pid))
    });
    assert!(saw_pgid, "reservation must record harness_pgid");

    // SIGKILL cai!
    send_signal("-KILL", cai_pid);
    let _ = guard.wait_exit(PATIENCE).expect("cai exited");

    // 1. Direct harness process MUST die immediately via PR_SET_PDEATHSIG!
    let harness_died = wait_until(PATIENCE, || !is_pid_live(harness_pid));
    assert!(
        harness_died,
        "direct harness pid {harness_pid} survived SIGKILL of cai (PR_SET_PDEATHSIG missing)"
    );

    // 2. While grandchild in harness_pgid is still alive, refresh + take MUST NOT reap reservation
    //    and MUST refuse to cross the reserve!
    assert!(
        is_pid_live(grandchild_pid),
        "grandchild {grandchild_pid} must still be alive in harness_pgid {harness_pid} to exercise group-liveness retention"
    );
    {
        let obs = Command::new(CAI_BIN)
            .args([
                "--vendors",
                v.to_str().unwrap(),
                "--accounts",
                a.to_str().unwrap(),
                "--profiles",
                p.to_str().unwrap(),
                "--state-dir",
                state.to_str().unwrap(),
                "quota",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(obs.status.success());

        let list = Command::new(CAI_BIN)
            .args([
                "--state-dir",
                state.to_str().unwrap(),
                "quota",
                "list",
                "--json",
            ])
            .output()
            .unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
        assert_eq!(
            rows.as_array().unwrap().len(),
            1,
            "reservation was reaped while grandchild in harness_pgid still lives!"
        );

        let my_pid = std::process::id().to_string();
        let take = Command::new(CAI_BIN)
            .args([
                "--vendors",
                v.to_str().unwrap(),
                "--accounts",
                a.to_str().unwrap(),
                "--profiles",
                p.to_str().unwrap(),
                "--state-dir",
                state.to_str().unwrap(),
                "quota",
                "take",
                "--pool",
                "acc1/g1",
                "--units",
                "1",
                "--holder",
                "competitor",
                "--pid",
                &my_pid,
            ])
            .output()
            .unwrap();
        assert!(
            !take.status.success(),
            "competitor crossed reserve while grandchild in harness_pgid still lives!"
        );

        // 3. Kill grandchild; once the entire process group is gone, reaping succeeds and marks
        //    acc1/g1 unknown!
        send_signal("-KILL", grandchild_pid);
        assert!(
            wait_until(PATIENCE, || !is_pgid_live(harness_pid)),
            "process group did not die after killing grandchild"
        );

        let list_after = Command::new(CAI_BIN)
            .args([
                "--state-dir",
                state.to_str().unwrap(),
                "quota",
                "list",
                "--json",
            ])
            .output()
            .unwrap();
        let rows_after: serde_json::Value = serde_json::from_slice(&list_after.stdout).unwrap();
        assert!(
            rows_after.as_array().unwrap().is_empty(),
            "reservation should be reaped once both cai and harness_pgid are dead"
        );
        let cache: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
                .unwrap();
        assert_eq!(
            cache["entries"]["acc1/g1"]["status"].as_str(),
            Some("error")
        );
    }
}

#[test]
fn b2_eval_sigterm_forwards_to_harness_group_and_settles_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("eval_harness.pids");
    let cases_dir = dir.path().join("cases/eval-hang");
    fs::create_dir_all(&cases_dir).unwrap();
    fs::write(
        cases_dir.join("case.toml"),
        "title = \"Hang\"\nbucket = \"rote\"\nprivate = false\nprompt = \"hi\"\n[gate]\nkind = \"command\"\ncommand = \"true\"\n",
    )
    .unwrap();

    let script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 &\nchild=$!\nprintf '%s %s\\n' \"$$\" \"$child\" > {}\nwait\n",
        pid_file.display()
    );
    let argv_toml = serde_json::to_string(&vec!["sh", "-c", &script]).unwrap();
    let (v, a, p) = write_catalog(dir.path(), &argv_toml, 50.0);
    let state = dir.path().join("state");
    let results = dir.path().join("results.jsonl");

    let child = Command::new(CAI_BIN)
        .args([
            "--vendors",
            v.to_str().unwrap(),
            "--accounts",
            a.to_str().unwrap(),
            "--profiles",
            p.to_str().unwrap(),
            "--cases",
            dir.path().join("cases").to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--harnesses-dir",
            dir.path().join("cards").to_str().unwrap(),
            "test",
            "run",
            "--no-cage",
            "--account",
            "acc1",
            "--model",
            "m1",
            "--case",
            "eval-hang",
            "--results",
            results.to_str().unwrap(),
            "--timeout",
            "30",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cai_pid = child.id();
    let mut guard = ChildCleanup::new(child);

    let pids_txt = wait_for_file(&pid_file, PATIENCE);
    let mut parts = pids_txt.split_whitespace();
    let harness_pid: u32 = parts.next().unwrap().parse().unwrap();
    let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
    guard.track_pgid(harness_pid);

    let saw_pgid = wait_until(PATIENCE, || {
        let Ok(txt) = fs::read_to_string(state.join("slots.json")) else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
            return false;
        };
        v["reservations"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|r| r["harness_pgid"].as_u64())
            == Some(u64::from(harness_pid))
    });
    assert!(saw_pgid, "eval reservation must record harness_pgid");

    send_signal("-TERM", cai_pid);
    let status = guard
        .wait_exit(PATIENCE)
        .expect("cai test run did not exit in time on SIGTERM");
    assert!(!status.success());
    assert!(!is_pgid_live(harness_pid));
    assert!(!is_pid_live(grandchild_pid));
    assert!(
        !results.exists(),
        "interrupted eval must not write a pass record"
    );
    let cache: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
            .unwrap();
    assert_eq!(
        cache["entries"]["acc1/g1"]["status"].as_str(),
        Some("error")
    );
}

#[test]
fn b2_run_timeout_kill_still_kills_harness_group() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("timeout_harness.pids");
    let brief = dir.path().join("brief.txt");
    fs::write(&brief, "work").unwrap();

    let script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 &\nchild=$!\nprintf '%s %s\\n' \"$$\" \"$child\" > {}\nwait\n",
        pid_file.display()
    );
    let argv_toml = serde_json::to_string(&vec!["sh", "-c", &script]).unwrap();
    let (v, a, p) = write_catalog(dir.path(), &argv_toml, 50.0);
    let state = dir.path().join("state");

    let start = Instant::now();
    let child = Command::new(CAI_BIN)
        .args([
            "--vendors",
            v.to_str().unwrap(),
            "--accounts",
            a.to_str().unwrap(),
            "--profiles",
            p.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--harnesses-dir",
            dir.path().join("cards").to_str().unwrap(),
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
            dir.path().to_str().unwrap(),
            "--runs",
            dir.path().join("runs.jsonl").to_str().unwrap(),
            "--timeout",
            "1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut guard = ChildCleanup::new(child);

    let pids_txt = wait_for_file(&pid_file, PATIENCE);
    let mut parts = pids_txt.split_whitespace();
    let harness_pid: u32 = parts.next().unwrap().parse().unwrap();
    let grandchild_pid: u32 = parts.next().unwrap().parse().unwrap();
    guard.track_pgid(harness_pid);

    let status = guard
        .wait_exit(PATIENCE)
        .expect("cai job climb did not exit after timeout");
    assert!(!status.success());
    assert!(start.elapsed() < PATIENCE, "timeout kill took too long");
    assert!(!is_pgid_live(harness_pid));
    assert!(!is_pid_live(grandchild_pid));
}
