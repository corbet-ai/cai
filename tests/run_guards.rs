//! Guards of `cai run` and `cai eval`: what must be refused, and that the right case still works.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const OK_HARNESS: &str =
    "#!/bin/sh\ncat >/dev/null\ntouch ran\nprintf '%s' '{\"result\":\"ok\"}'\n";

fn exe(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A harness card `name` with one launch per entry of `launches` (access id), all running
/// the binary `name` from the fixture's `bin/`.
fn card(name: &str, maker: &str, review_only: bool, launch: &str, extra: &str) -> String {
    let unverified = |keys: &str| -> String {
        keys.split(' ')
            .map(|k| format!("{k} = \"unverified\"\n"))
            .collect()
    };
    let texts =
        "binary version headless model_flag list_models permissions_flag login quota_reading notes";
    let output = "flag final_text input_tokens output_tokens cache_tokens cost duration error_kind";
    format!(
        "harness = \"{name}\"\nbinary = \"{name}\"\nlauncher = \"{name}\"\nversion = \"stub\"\n\
         headless = \"stub\"\nmodel_flag = \"--model\"\nlist_models = \"none\"\n\
         permissions_flag = \"none\"\nenvironment = []\nlogin = \"stub\"\nquota_reading = \"none\"\n\
         notes = \"stub\"\nreview_only = {review_only}\n\n\
         [[launches]]\nid = \"{launch}\"\nmaker = \"{maker}\"\n\
         argv = [\"{name}\", \"--model\", \"{{model}}\"]\nbrief_via = \"stdin\"\n\
         output = \"claude-json\"\ntimeout_secs = 30\n{extra}\n\
         [usage]\ntokens = \"stub\"\n\n[output]\n{}\n[exit_codes]\nheadless_run = \"unverified\"\n\n\
         [origin]\nenvironment = \"unverified\"\n{}\n[origin.output]\n{}\n\
         [origin.exit_codes]\nheadless_run = \"unverified\"\n",
        unverified(output),
        unverified(texts),
        unverified(output),
    )
}

fn remote(bundle: &str, fetch: &str) -> String {
    format!(
        "[launches.remote]\nhost = \"stub-host\"\nremote_workdir = \"/tmp/stub/{{order_id}}\"\n\
         bundle_argv = [\"{bundle}\"]\ncopy_argv = [\"true\"]\nunpack_argv = [\"true\"]\n\
         fetch_argv = [\"{fetch}\"]\ncleanup_argv = [\"true\"]\n"
    )
}

/// One subscription account with one pool; offer `i` is model `m{i}` (maker `mk{i}`) on
/// access `a{i}` of harness `h{i}`, tried in this order.
struct Fx {
    dir: tempfile::TempDir,
}

impl Fx {
    fn new(offers: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for sub in ["v", "a", "p/kinds", "cards", "bin", "work", "cases"] {
            fs::create_dir_all(d.join(sub)).unwrap();
        }
        let mut vendor = String::from("title = \"V\"\n");
        let mut kind = String::from(
            "kind = \"rote\"\ndefault_tier = \"fast\"\n[[tiers]]\nid = \"fast\"\n[tiers.settings]\n",
        );
        let mut enabled = Vec::new();
        for i in 1..=offers {
            vendor += &format!(
                "[[access]]\nid = \"a{i}\"\npath = \"h\"\nharness = \"h{i}\"\nargv = [\"h{i}\"]\n\
                 output = \"claude-json\"\nbrief_via = \"stdin\"\ntimeout_secs = 30\n\
                 [[models]]\nid = \"m{i}\"\nmaker = \"mk{i}\"\naccess = [\"a{i}\"]\nquota_group = \"g\"\n"
            );
            kind += &format!("[[tiers.candidates]]\naccount = \"acc\"\nmodel = \"m{i}\"\n");
            enabled.push(format!("\"a{i}\""));
        }
        fs::write(d.join("v/vend.toml"), vendor).unwrap();
        fs::write(d.join("p/kinds/rote.toml"), kind).unwrap();
        fs::write(d.join("p/order.toml"), "account_order = [\"acc\"]\n").unwrap();
        fs::write(
            d.join("a/acc.toml"),
            format!(
                "title = \"A\"\nvendor = \"vend\"\nform = \"subscription\"\nzones = [\"public\"]\n\
                 enabled_access = [{}]\n[[pools]]\nid = \"acc/g\"\nquota_groups = [\"g\"]\n\
                 unit = \"percent\"\ncapacity = 100.0\nprotected_reserve = 10.0\n\
                 [pools.observer]\nkind = \"agy-usage\"\ngroup = \"G\"\nargv = [\"{}\"]\n",
                enabled.join(", "),
                d.join("observe.sh").display()
            ),
        )
        .unwrap();
        fs::write(d.join("brief.txt"), "work").unwrap();
        let fx = Self { dir };
        fx.observer("");
        for i in 1..=offers {
            fx.harness(i, OK_HARNESS);
            fx.card(i, &format!("mk{i}"), false, "");
        }
        fx
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    /// The observer counts its calls; `before` runs first, with `$n` the call number.
    fn observer(&self, before: &str) {
        let calls = self.path("calls");
        exe(
            &self.path("observe.sh"),
            &format!(
                "#!/bin/sh\necho x >>{0}\nn=$(wc -l <{0})\n{before}\n\
                 printf 'G\\tWindow\\t50%%\\t2099-01-01T00:00:00Z\\n'\n",
                calls.display()
            ),
        );
    }

    fn harness(&self, i: usize, body: &str) {
        exe(&self.path(&format!("bin/h{i}")), body);
    }

    fn card(&self, i: usize, maker: &str, review_only: bool, extra: &str) {
        let toml = card(
            &format!("h{i}"),
            maker,
            review_only,
            &format!("a{i}"),
            extra,
        );
        fs::write(self.path(&format!("cards/h{i}.toml")), toml).unwrap();
    }

    fn cai(&self, args: &[&str]) -> Output {
        let d = self.dir.path();
        fs::write(
            d.join("launchers.toml"),
            (1..=3)
                .map(|i| format!("h{i} = \"{}\"\n", d.join("bin").display()))
                .collect::<String>(),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_cai"))
            .current_dir(d)
            .args([
                "--harnesses-dir",
                "cards",
                "--state-dir",
                "state",
                "--cases",
                "cases",
            ])
            .args(["--launcher-config", "launchers.toml"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(20) {
                child.kill().unwrap();
                panic!("cai did not end: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    fn run(&self, extra: &[&str]) -> Output {
        let mut args = vec![
            "run",
            "--kind",
            "rote",
            "--brief",
            "brief.txt",
            "--gate",
            "true",
            "--dir",
            "work",
            "--runs",
            "runs.jsonl",
        ];
        args.extend(extra);
        self.cai(&args)
    }

    /// Completed journal lines.
    fn journal(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.path("runs.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .filter(|r| r["inflight"] != true)
            .collect()
    }

    fn harness_ran(&self) -> bool {
        self.path("work/ran").exists()
    }
}

fn code(o: &Output) -> i32 {
    o.status
        .code()
        .unwrap_or_else(|| panic!("killed: {}", String::from_utf8_lossy(&o.stderr)))
}

#[test]
fn excluded_maker_is_checked_against_the_card() {
    // The declarations say mk1, the card says the launch serves the excluded maker.
    for card_maker in ["banned", "someone-else"] {
        let fx = Fx::new(1);
        fx.card(1, card_maker, false, "");
        let out = fx.run(&["--exclude-maker", "banned"]);
        assert_eq!(code(&out), 2, "{card_maker}");
        assert!(!fx.harness_ran(), "{card_maker}");
    }
    let fx = Fx::new(1);
    assert_eq!(code(&fx.run(&["--exclude-maker", "banned"])), 0);
    assert!(fx.harness_ran());
}

#[test]
fn an_offer_without_a_card_never_runs_the_vendor_argv() {
    let fx = Fx::new(1);
    fs::remove_file(fx.path("cards/h1.toml")).unwrap();
    // The vendor's own argv would be found on PATH.
    let path = format!(
        "{}:{}",
        fx.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_cai"))
        .current_dir(fx.dir.path())
        .env("PATH", path)
        .args([
            "--harnesses-dir",
            "cards",
            "--state-dir",
            "state",
            "run",
            "--kind",
            "rote",
        ])
        .args([
            "--brief",
            "brief.txt",
            "--gate",
            "true",
            "--dir",
            "work",
            "--runs",
            "runs.jsonl",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&out), 2);
    assert!(!fx.harness_ran());
}

#[test]
fn a_review_only_card_ends_a_waiting_build_order() {
    let fx = Fx::new(1);
    fx.card(1, "mk1", true, "");
    assert_eq!(code(&fx.run(&["--type", "wait"])), 2);
    assert!(!fx.harness_ran());
    assert_eq!(
        code(&fx.run(&["--type", "wait", "--not-maker", "other"])),
        0
    );
    assert!(fx.harness_ran());
}

#[test]
fn order_id_and_deadline_are_checked_before_anything_runs() {
    let fx = Fx::new(1);
    for bad in ["../up", "a b", "x;touch pwn", "..", "a/b"] {
        assert_eq!(code(&fx.run(&["--order-id", bad])), 2, "{bad}");
    }
    assert_eq!(
        code(&fx.run(&["--type", "wait", "--deadline", "tomorrow"])),
        2
    );
    assert!(!fx.harness_ran());
    assert!(!fx.path("calls").exists(), "refused before observing");
    let ok = fx.run(&[
        "--order-id",
        "o-1.a_B",
        "--deadline",
        "2099-01-01T00:00:00Z",
    ]);
    assert_eq!(code(&ok), 0, "{}", String::from_utf8_lossy(&ok.stderr));
}

#[test]
fn a_failed_fetch_from_the_remote_fails_the_attempt_without_the_gate() {
    for (fetch, want, pass) in [("false", 1, false), ("true", 0, true)] {
        let fx = Fx::new(1);
        fx.card(1, "mk1", false, &remote("true", fetch));
        assert_eq!(code(&fx.run(&[])), want, "fetch {fetch}");
        let rows = fx.journal();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["pass"], pass);
        assert_eq!(rows[0]["gate"].is_null(), !pass, "{rows:?}");
    }
}

#[test]
fn a_harness_that_never_started_leaves_the_shared_pool_usable() {
    // Staging fails on the first offer, or its program cannot be executed.
    for spawn_fails in [false, true] {
        let fx = Fx::new(2);
        if spawn_fails {
            fx.harness(1, "#!/nonexistent/interpreter\n");
        } else {
            fx.card(1, "mk1", false, &remote("false", "true"));
        }
        let out = fx.run(&[]);
        assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
        let rows = fx.journal();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["error"]["kind"], "start_failed");
        assert_eq!(rows[1]["attempt"], 1, "a start failure is not an attempt");
        assert_eq!(rows[1]["pass"], true);
    }
}

/// Signals `cai` while it reads the pool again after the harness (the second observer call).
const SIGNAL_AT_SETTLEMENT: &str = "[ $n -eq 2 ] && { kill -INT $PPID; sleep 0.2; }";

#[test]
fn a_signal_during_settlement_ends_the_order_after_it() {
    let fx = Fx::new(2);
    fx.harness(1, "#!/bin/sh\ncat >/dev/null\nexit 1\n");
    fx.observer(SIGNAL_AT_SETTLEMENT);
    let out = fx.run(&[]);
    assert_eq!(code(&out), 130);
    assert_eq!(fx.journal().len(), 1);
    assert!(!fx.harness_ran(), "no further attempt after a signal");
    let slots = String::from_utf8(fx.cai(&["slot", "list"]).stdout).unwrap();
    assert!(slots.contains("no active slots"), "{slots}");
}

fn case(fx: &Fx, id: &str, private: bool) {
    fs::create_dir_all(fx.path("cases").join(id)).unwrap();
    fs::write(
        fx.path("cases").join(id).join("case.toml"),
        format!(
            "title = \"c\"\nbucket = \"rote\"\nprivate = {private}\nprompt = \"p\"\n\
             [gate]\nkind = \"command\"\ncommand = \"true\"\n"
        ),
    )
    .unwrap();
}

fn eval(fx: &Fx) -> Output {
    // `cai eval` runs the vendor's argv, found on PATH.
    let path = format!(
        "{}:{}",
        fx.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    Command::new(env!("CARGO_BIN_EXE_cai"))
        .current_dir(fx.dir.path())
        .env("PATH", path)
        .args([
            "--state-dir",
            "state",
            "--cases",
            "cases",
            "eval",
            "--account",
            "acc",
        ])
        .args(["--model", "m1", "--results", "results.jsonl"])
        .output()
        .unwrap()
}

#[test]
fn eval_succeeds_only_when_every_case_gave_a_result() {
    let fx = Fx::new(1);
    case(&fx, "open", false);
    assert_eq!(code(&eval(&fx)), 0);
    // The account allows no private work: that case is not run.
    case(&fx, "secret", true);
    assert_eq!(code(&eval(&fx)), 2);
    // A failing case takes precedence over a refused case (exit 1).
    fs::write(
        fx.path("cases/open/case.toml"),
        "title = \"c\"\nbucket = \"rote\"\nprivate = false\nprompt = \"p\"\n\
         [gate]\nkind = \"command\"\ncommand = \"false\"\n",
    )
    .unwrap();
    assert_eq!(code(&eval(&fx)), 1);
}

#[test]
fn a_signal_during_eval_settlement_stops_after_it() {
    let fx = Fx::new(1);
    case(&fx, "one", false);
    case(&fx, "two", false);
    fx.observer(SIGNAL_AT_SETTLEMENT);
    let out = eval(&fx);
    assert_eq!(code(&out), 130);
    let results = fs::read_to_string(fx.path("results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 1, "the second case must not start");
}

#[test]
fn a_signal_during_eval_gate_kills_the_gate_and_stops() {
    let fx = Fx::new(1);
    let ready = fx.path("gate.pid");
    fs::create_dir_all(fx.path("cases/slow")).unwrap();
    fs::write(
        fx.path("cases/slow/case.toml"),
        format!(
            "title = \"slow\"\nbucket = \"rote\"\nprivate = false\nprompt = \"p\"\n\
             [gate]\nkind = \"command\"\ncommand = \"echo $$ > '{}' && sleep 30\"\n\
             timeout_secs = 30\n",
            ready.display()
        ),
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        fx.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_cai"))
        .current_dir(fx.dir.path())
        .env("PATH", path)
        .args([
            "--state-dir",
            "state",
            "--cases",
            "cases",
            "eval",
            "--account",
            "acc",
            "--model",
            "m1",
            "--results",
            "results.jsonl",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !ready.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "gate never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let gate_pid: u32 = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();
    let kill_start = Instant::now();
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if kill_start.elapsed() > Duration::from_secs(5) {
            child.kill().unwrap();
            panic!("cai eval blocked instead of stopping on SIGINT during gate");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(code(&out), 130, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        !Path::new(&format!("/proc/{gate_pid}")).exists(),
        "gate process {gate_pid} still alive after SIGINT"
    );
    assert!(!fx.path("results.jsonl").exists());
    let slots = String::from_utf8(fx.cai(&["slot", "list"]).stdout).unwrap();
    assert!(slots.contains("no active slots"), "{slots}");
}

#[test]
fn a_signal_during_eval_slot_refusal_stops_instead_of_continuing() {
    use std::io::Write;
    let fx = Fx::new(1);
    let c1_dir = fx.path("cases/c1");
    fs::create_dir_all(&c1_dir).unwrap();
    let fifo = c1_dir.join("p.txt");
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .unwrap();
    fs::write(
        c1_dir.join("case.toml"),
        "title = \"c1\"\nbucket = \"rote\"\nprivate = false\nprompt_file = \"p.txt\"\n\
         [gate]\nkind = \"command\"\ncommand = \"true\"\n",
    )
    .unwrap();
    case(&fx, "c2", false);

    let cat = cai::m::Catalog::load(&fx.path("v"), &fx.path("a"), &fx.path("p")).unwrap();
    let ledger = cai::s::Ledger::new(fx.path("state"));
    let cases = cai::b::case::load_all(&fx.path("cases")).unwrap();
    let opts = cai::run::EvalOptions {
        account: "acc".into(),
        model: "m1".into(),
        access: None,
        timeout_override: None,
        results_path: fx.path("results.jsonl"),
        units: 1.0,
        holder: "test".into(),
        quota_timeout: Some(5),
        max_age_secs: 0,
    };

    // Keep SignalGuard active across the in-process eval so the signal stays pending
    // without racing flock() in acquire_offer_slots.
    let _outer = cai::h::proc::SignalGuard::install().unwrap();
    let cache_path = fx.path("state/observe-cache.json");
    let pid = std::process::id().to_string();
    let helper = std::thread::spawn(move || {
        // Blocks until initial_obs() finishes and c1's prepare_case opens the FIFO for reading.
        let mut f = fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        let mut cache: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
        cache["entries"]["acc/g"]["windows"][0]["left"] = serde_json::json!(0.0);
        fs::write(&cache_path, serde_json::to_string(&cache).unwrap()).unwrap();
        Command::new("kill").args(["-INT", &pid]).status().unwrap();
        let start = Instant::now();
        while cai::h::proc::pending_signal() == 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "SIGINT never became pending"
            );
            std::thread::yield_now();
        }
        f.write_all(b"work\n").unwrap();
    });

    let res = cai::run::eval_cases(&cat, &ledger, &cases, &opts, None);
    helper.join().unwrap();
    drop(_outer);

    let err = res.expect_err("eval_cases must stop with InterruptedError on pending signal");
    assert!(err.is::<cai::run::InterruptedError>(), "{err:#}");
    assert!(
        !fx.path("results.jsonl").exists(),
        "case 2 must not run after SIGINT during refused take"
    );
}

#[test]
fn run_verdict_and_outcome_join_in_report() {
    let fx = Fx::new(1);
    let out1 = fx.run(&["--order-id", "o-join-1"]);
    assert_eq!(code(&out1), 0, "{}", String::from_utf8_lossy(&out1.stderr));
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let first: Vec<&str> = stdout1.lines().next().unwrap().split_whitespace().collect();
    assert_eq!(&first[..4], &["order", "o-join-1", "slice", "o-join-1"]);
    assert_eq!(first[4], "request");
    assert!(first[5].starts_with("r-"), "{first:?}");
    let req1 = first[5];

    // Every journal line (inflight and completed) carries all three ids.
    let all_lines: Vec<serde_json::Value> = fs::read_to_string(fx.path("runs.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(all_lines.len() >= 2, "{all_lines:?}");
    for row in &all_lines {
        assert_eq!(row["order_id"], "o-join-1", "{row}");
        assert_eq!(row["slice_id"], "o-join-1", "{row}");
        assert_eq!(row["request_id"], req1, "{row}");
    }

    let base = "1".repeat(40);
    let tip = "2".repeat(40);
    let landed = "3".repeat(40);
    for (v, sid) in [("FIX", "s-1"), ("LAND", "s-2")] {
        let vo = fx.cai(&[
            "verdict",
            "o-join-1",
            v,
            "--by",
            "rev@git.example.org",
            "--slice-id",
            "o-join-1",
            "--request-id",
            req1,
            "--base",
            &base,
            "--tip",
            &tip,
            "--maker",
            "mk1",
            "--session-id",
            sid,
            "--events",
            "events.jsonl",
        ]);
        assert_eq!(code(&vo), 0, "{}", String::from_utf8_lossy(&vo.stderr));
    }
    let outcome_file = fx.path("outcome.json");
    fs::write(
        &outcome_file,
        format!(
            r#"{{"version":1,"order_id":"o-join-1","slice_id":"o-join-1","request_id":"{req1}","landed_commit":"{landed}"}}"#
        ),
    )
    .unwrap();
    let oo = fx.cai(&[
        "outcome",
        "--from",
        "outcome.json",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));

    let rep = fx.cai(&[
        "report",
        "--runs",
        "runs.jsonl",
        "--results",
        "none.jsonl",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&rep), 0, "{}", String::from_utf8_lossy(&rep.stderr));
    let report = String::from_utf8_lossy(&rep.stdout);
    let row: Vec<&str> = report
        .lines()
        .find(|l| l.contains("acc/m1/a1"))
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(&row[row.len() - 2..], &["1", "2.0"], "{report}");

    // A second run on the same order gets a new request id.
    std::thread::sleep(Duration::from_secs(1));
    let out2 = fx.run(&["--order-id", "o-join-1"]);
    assert_eq!(code(&out2), 0, "{}", String::from_utf8_lossy(&out2.stderr));
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let second: Vec<&str> = stdout2.lines().next().unwrap().split_whitespace().collect();
    assert_ne!(second[5], req1, "second run must be a new attempt");
}

#[test]
fn verdict_for_another_request_is_not_counted() {
    let fx = Fx::new(2);
    let out = fx.run(&[
        "--order-id",
        "o-other",
        "--slice-id",
        "s-1",
        "--request-id",
        "r-1",
    ]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));

    let base = "1".repeat(40);
    let tip = "2".repeat(40);
    let landed = "3".repeat(40);
    // Bound verdict and outcome for a different slice/request and for an unrelated order.
    for (oid, sid, rid, sess) in [
        ("o-other", "s-2", "r-2", "sess-2"),
        ("o-unrelated", "s-9", "r-9", "sess-9"),
    ] {
        let vo = fx.cai(&[
            "verdict",
            oid,
            "LAND",
            "--by",
            "rev@git.example.org",
            "--slice-id",
            sid,
            "--request-id",
            rid,
            "--base",
            &base,
            "--tip",
            &tip,
            "--maker",
            "mk1",
            "--session-id",
            sess,
            "--events",
            "events.jsonl",
        ]);
        assert_eq!(code(&vo), 0, "{}", String::from_utf8_lossy(&vo.stderr));
        let path = fx.path(&format!("outcome-{rid}.json"));
        fs::write(
            &path,
            format!(
                r#"{{"version":1,"order_id":"{oid}","slice_id":"{sid}","request_id":"{rid}","landed_commit":"{landed}"}}"#
            ),
        )
        .unwrap();
        let oo = fx.cai(&[
            "outcome",
            "--from",
            &format!("outcome-{rid}.json"),
            "--events",
            "events.jsonl",
        ]);
        assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));
    }
    let rep = fx.cai(&[
        "report",
        "--runs",
        "runs.jsonl",
        "--results",
        "none.jsonl",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&rep), 0);
    let report = String::from_utf8_lossy(&rep.stdout);
    let row: Vec<&str> = report
        .lines()
        .find(|l| l.contains("acc/m1/a1"))
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(&row[row.len() - 2..], &["0", "0.0"], "{report}");

    // Same (order, slice), two attempts on different offers: landing r-b credits only m2.
    let fx2 = Fx::new(2);
    let r_a = fx2.run(&[
        "--order-id",
        "o-same",
        "--slice-id",
        "s-same",
        "--request-id",
        "r-a",
    ]);
    assert_eq!(code(&r_a), 0, "{}", String::from_utf8_lossy(&r_a.stderr));
    let r_b = fx2.run(&[
        "--order-id",
        "o-same",
        "--slice-id",
        "s-same",
        "--request-id",
        "r-b",
        "--exclude-maker",
        "mk1",
    ]);
    assert_eq!(code(&r_b), 0, "{}", String::from_utf8_lossy(&r_b.stderr));
    let ob = fx2.path("outcome-rb.json");
    fs::write(
        &ob,
        format!(
            r#"{{"version":1,"order_id":"o-same","slice_id":"s-same","request_id":"r-b","landed_commit":"{landed}"}}"#
        ),
    )
    .unwrap();
    let oo = fx2.cai(&[
        "outcome",
        "--from",
        "outcome-rb.json",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));
    let rep2 = fx2.cai(&[
        "report",
        "--runs",
        "runs.jsonl",
        "--results",
        "none.jsonl",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&rep2), 0);
    let report2 = String::from_utf8_lossy(&rep2.stdout);
    let m1: Vec<&str> = report2
        .lines()
        .find(|l| l.contains("acc/m1/a1"))
        .unwrap()
        .split_whitespace()
        .collect();
    let m2: Vec<&str> = report2
        .lines()
        .find(|l| l.contains("acc/m2/a2"))
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(m1[m1.len() - 2], "0", "{report2}");
    assert_eq!(m2[m2.len() - 2], "1", "{report2}");
}
