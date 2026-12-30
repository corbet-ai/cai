//! Guards of `cai job climb` and `cai test run`: what must be refused, and that the right case still works.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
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

    /// The harness is given the path of the brief instead of its text.
    fn takes_a_file(&self, i: usize) {
        let path = self.path(&format!("cards/h{i}.toml"));
        let toml = fs::read_to_string(&path).unwrap();
        let toml = toml
            .replace(
                "\"{model}\"]",
                "\"{model}\", \"--brief\", \"{brief_file}\"]",
            )
            .replace("brief_via = \"stdin\"", "brief_via = \"file-arg\"");
        fs::write(path, toml).unwrap();
    }

    fn cai(&self, args: &[&str]) -> Output {
        ended(self.start(args))
    }

    fn start(&self, args: &[&str]) -> Child {
        let d = self.dir.path();
        fs::write(
            d.join("launchers.toml"),
            (1..=3)
                .map(|i| format!("h{i} = \"{}\"\n", d.join("bin").display()))
                .collect::<String>(),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_cai"))
            .current_dir(d)
            .env_remove("CAI_CAGE")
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
            .unwrap()
    }

    /// A cage that knows the harnesses `names`, notes what it is told to start, and starts it as
    /// it is. The file `cage-refuses` names one harness it does not start after all.
    fn cage(&self, names: &[&str]) -> String {
        let d = self.dir.path().display();
        fs::write(self.path("cage-names"), names.join("\n")).unwrap();
        exe(
            &self.path("cage"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = --list ] && exec cat {d}/cage-names\n\
                 echo \"$*\" >>{d}/cage-log\nshift\n\
                 if [ \"${{1##*/}}\" = \"$(cat {d}/cage-refuses 2>/dev/null)\" ]; then\n\
                 echo 'its key is missing' >\"$CAGE_REFUSAL\"\nexit 125\nfi\nexec \"$@\"\n"
            ),
        );
        self.path("cage").to_str().unwrap().to_owned()
    }

    /// What the cage was told to start.
    fn caged(&self) -> Vec<String> {
        let log = fs::read_to_string(self.path("cage-log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    fn run(&self, extra: &[&str]) -> Output {
        let mut args = vec!["--zone", "public", "--no-cage"];
        args.extend(extra);
        self.order(&args)
    }

    fn run_in(&self, cage: &str, extra: &[&str]) -> Output {
        let mut args = vec!["--zone", "public", "--cage", cage];
        args.extend(extra);
        self.order(&args)
    }

    /// An order that says nothing of its zone and its cage.
    fn order(&self, extra: &[&str]) -> Output {
        self.order_with_gate("true", extra)
    }

    fn order_with_gate(&self, gate: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "job",
            "climb",
            "--kind",
            "rote",
            "--brief",
            "brief.txt",
            "--gate",
            gate,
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

fn ended(mut cai: Child) -> Output {
    let start = Instant::now();
    while cai.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(20) {
            cai.kill().unwrap();
            panic!("cai did not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cai.wait_with_output().unwrap()
}

fn code(o: &Output) -> i32 {
    o.status
        .code()
        .unwrap_or_else(|| panic!("killed: {}", String::from_utf8_lossy(&o.stderr)))
}

fn said(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn run_must_be_told_who_may_see_the_brief_and_what_holds_the_harness() {
    let fx = Fx::new(1);
    let public = ["--zone", "public", "--no-cage"];
    for (how, why) in [
        (&["--no-cage"][..], "--zone"),
        (&["--zone", "public"], "say --no-cage"),
        (&["--zone", "public", "--cage", "cage"], "absolute path"),
        (
            &[&public[..], &["--price-limit", "any"]].concat(),
            "cai job",
        ),
        (&[&public[..], &["--model", "m9"]].concat(), "which has m1"),
        (&[&public[..], &["--kind", "x"]].concat(), "cannot be used"),
    ] {
        let out = fx.order(how);
        assert_eq!(code(&out), 2, "{how:?}: {}", said(&out));
        assert!(said(&out).contains(why), "{how:?}: {}", said(&out));
    }
    assert!(!fx.harness_ran());
    assert!(!fx.path("calls").exists(), "refused before a quota is read");
}

#[test]
fn a_named_model_runs_and_no_other() {
    let fx = Fx::new(2);
    let out = fx.run(&["--model", "m2"]);
    assert_eq!(code(&out), 0, "{}", said(&out));
    let rows = fx.journal();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["offer"], "acc/m2/a2");
}

#[test]
fn an_offer_that_cannot_start_here_is_passed_over_and_said() {
    for (known, why) in [
        (&["h2", "sh"][..], "the cage has no settings for h1"),
        (&["h1", "h2", "sh"], "its launcher h1 is not installed"),
    ] {
        let fx = Fx::new(2);
        let cage = fx.cage(known);
        if known.contains(&"h1") {
            fs::remove_file(fx.path("bin/h1")).unwrap();
        }
        let out = fx.run_in(&cage, &[]);
        assert_eq!(code(&out), 0, "{}", said(&out));
        // Neither an attempt nor a line in the journal: it says nothing about the model.
        let rows = fx.journal();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["offer"], "acc/m2/a2");
        assert_eq!(rows[0]["attempt"], 1);
        let line = format!("cai job climb: passed over: acc/m1: {why}\n");
        assert_eq!(said(&out).matches(&line).count(), 1, "{}", said(&out));
    }
}

#[test]
fn a_refusal_of_the_cage_is_no_attempt_and_costs_no_reading() {
    let fx = Fx::new(2);
    let cage = fx.cage(&["h1", "h2", "sh"]);
    fs::write(fx.path("cage-refuses"), "h1").unwrap();
    let out = fx.run_in(&cage, &[]);
    assert_eq!(code(&out), 0, "{}", said(&out));
    let rows = fx.journal();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["error"]["kind"], "start_failed");
    assert_eq!(rows[1]["attempt"], 1, "a refused start is not an attempt");
    assert_eq!(rows[1]["pass"], true);
    let line = "did not start: acc/m1/a1: the cage refused it: its key is missing";
    assert!(said(&out).contains(line), "{}", said(&out));
    // One reading to choose by; none for the start that never was, and none after the run.
    let calls = fs::read_to_string(fx.path("calls")).unwrap();
    assert_eq!(calls.lines().count(), 1);
    let slots = String::from_utf8(fx.cai(&["quota", "list"]).stdout).unwrap();
    assert!(slots.contains("no active slots"), "{slots}");
}

#[test]
fn the_gate_runs_in_the_cage_like_the_harness() {
    let fx = Fx::new(1);
    let work = fx.path("work").canonicalize().unwrap();
    let cage = fx.cage(&["h1", "sh"]);
    let out = fx.run_in(&cage, &[]);
    assert_eq!(code(&out), 0, "{}", said(&out));
    let harness = fx.path("bin/h1");
    let (work, harness) = (work.display(), harness.display());
    assert_eq!(
        fx.caged(),
        [
            format!("{work} {harness} --model m1"),
            format!("{work} sh -c true")
        ]
    );

    // A cage that cannot hold the gate: nothing is started whose result nobody could judge.
    let fx = Fx::new(1);
    let cage = fx.cage(&["h1"]);
    let out = fx.run_in(&cage, &[]);
    assert_eq!(code(&out), 2);
    assert!(said(&out).contains("no settings for sh"), "{}", said(&out));
    assert!(!fx.harness_ran() && fx.caged().is_empty());

    // Refused after all: the piece is not judged, and the model has not failed.
    let fx = Fx::new(1);
    let cage = fx.cage(&["h1", "sh"]);
    fs::write(fx.path("cage-refuses"), "sh").unwrap();
    assert_eq!(code(&fx.run_in(&cage, &[])), 1);
    let rows = fx.journal();
    assert_eq!(rows[0]["error"]["kind"], "gate_start_failed", "{rows:?}");
    assert!(rows[0]["gate"].is_null(), "{rows:?}");
}

/// Copies the brief it is given a path to, then writes over it.
const FILE_HARNESS: &str = "#!/bin/sh\ncat \"$4\" >\"seen$2\"\nstat -c %a \"$4\" >>modes\n\
     echo changed >\"$4\"\nprintf '%s' '{\"result\":\"ok\"}'\n";

#[test]
fn a_harness_in_the_cage_finds_a_copy_of_the_brief_in_its_folder() {
    let fx = Fx::new(2);
    let cage = fx.cage(&["h1", "h2", "sh"]);
    for i in [1, 2] {
        fx.harness(i, FILE_HARNESS);
        fx.takes_a_file(i);
    }
    // A file of the caller's own is there already, and no name is taken from it.
    fs::write(fx.path("work/brief.md"), "mine").unwrap();
    // The gate finds the work alone; it lets the second attempt pass.
    let gate = "test ! -e brief-2.md && test -e seenm2";
    let out = fx.order_with_gate(gate, &["--zone", "public", "--cage", &cage]);
    assert_eq!(code(&out), 0, "{}", said(&out));
    let read = |name: &str| fs::read_to_string(fx.path("work").join(name)).unwrap();
    assert_eq!(read("seenm1"), "work");
    assert_eq!(read("seenm2"), "work", "not what the first attempt left");
    assert_eq!(read("modes"), "600\n600\n");
    assert_eq!(read("brief.md"), "mine");
    assert!(!fx.path("work/brief-2.md").exists());
    assert_eq!(fs::read_to_string(fx.path("brief.txt")).unwrap(), "work");
}

#[test]
fn a_quota_is_read_only_when_its_offer_is_looked_at() {
    let fx = Fx::new(1);
    // A second account that serves the same model, with a meter of its own.
    let account = fs::read_to_string(fx.path("a/acc.toml")).unwrap();
    let second = account
        .replace("acc/g", "acc2/g")
        .replace("observe.sh", "observe2.sh");
    fs::write(fx.path("a/acc2.toml"), second).unwrap();
    let meter = fs::read_to_string(fx.path("observe.sh")).unwrap();
    exe(&fx.path("observe2.sh"), &meter.replace("calls", "calls2"));
    let kind = fx.path("p/kinds/rote.toml");
    let text = fs::read_to_string(&kind).unwrap()
        + "[[tiers.candidates]]\naccount = \"acc2\"\nmodel = \"m1\"\n";
    fs::write(&kind, text).unwrap();
    let order = "account_order = [\"acc\", \"acc2\"]\n";
    fs::write(fx.path("p/order.toml"), order).unwrap();

    assert_eq!(code(&fx.run(&[])), 0);
    assert!(!fx.path("calls2").exists(), "the first offer served");
    fx.harness(1, "#!/bin/sh\ncat >/dev/null\nexit 1\n");
    assert_eq!(code(&fx.run(&[])), 1);
    assert!(fx.path("calls2").exists(), "the first one failed");
}

#[test]
fn offers_say_what_speaks_against_a_start_here() {
    let fx = Fx::new(2);
    let cage = fx.cage(&["h2", "sh"]);
    let out = fx.cai(&["offers", "--json", "--cage", &cage]);
    let offers: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(offers[0]["runnable"], false);
    assert_eq!(offers[0]["why_not"], "the cage has no settings for h1");
    assert_eq!(offers[1]["runnable"], true);
    assert!(offers[1].get("why_not").is_none());
    // Without a cage the same offer starts.
    let out = fx.cai(&["offers", "--json"]);
    let offers: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(offers[0]["runnable"], true);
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
            "job",
            "climb",
            "--zone",
            "public",
            "--no-cage",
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

/// Start `cai`, whose harness then ends with `last_words`, and send it a signal between the line of
/// that run in `log` and the end of its slots, for which it needs the lock.
fn signalled_before_its_slots_end(fx: &Fx, args: &[&str], last_words: &str, log: &str) -> Output {
    let (state, go) = (fx.path("state"), fx.path("go"));
    let body = format!(
        "#!/bin/sh\ncat >/dev/null\nwhile [ ! -e {} ]; do sleep 0.02; done\n{last_words}\n",
        go.display()
    );
    fx.harness(1, &body);
    let until = |file: &str, says: fn(&str) -> bool| {
        let start = Instant::now();
        while !says(&fs::read_to_string(fx.path(file)).unwrap_or_default()) {
            assert!(start.elapsed() < Duration::from_secs(10), "{file}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let cai = fx.start(args);
    until("state/slots.json", |slots| slots.contains("harness_pgid"));
    let lock = cai::o::StateLock::acquire(&state).unwrap();
    fs::write(&go, "").unwrap();
    until(log, |lines| lines.lines().any(|l| !l.contains("inflight")));
    let pid = cai.id().to_string();
    Command::new("kill").args(["-INT", &pid]).status().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    drop(lock);
    ended(cai)
}

#[test]
fn a_signal_before_the_slots_end_ends_the_order_after_them() {
    let fx = Fx::new(2);
    let mut args = vec!["job", "climb", "--kind", "rote", "--brief", "brief.txt"];
    args.extend(["--gate", "true", "--dir", "work", "--runs", "runs.jsonl"]);
    args.extend(["--zone", "public", "--no-cage"]);
    let out = signalled_before_its_slots_end(&fx, &args, "exit 1", "runs.jsonl");
    assert_eq!(code(&out), 130, "{}", said(&out));
    assert_eq!(fx.journal().len(), 1);
    assert!(!fx.harness_ran(), "no further attempt after a signal");
    let slots = String::from_utf8(fx.cai(&["quota", "list"]).stdout).unwrap();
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

const EVAL: &str = "test run --no-cage --account acc --model m1 --results results.jsonl";

fn eval(fx: &Fx) -> Output {
    fx.cai(&EVAL.split(' ').collect::<Vec<_>>())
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
fn a_case_runs_in_the_cage_with_its_brief_in_the_folder() {
    let fx = Fx::new(1);
    fx.harness(1, FILE_HARNESS);
    fx.takes_a_file(1);
    case(&fx, "open", false);
    let toml = fs::read_to_string(fx.path("cases/open/case.toml")).unwrap();
    let toml = toml.replace("command = \"true\"", "command = \"grep -qx p seenm1\"");
    fs::write(fx.path("cases/open/case.toml"), toml).unwrap();
    let eval_in = |cage: &str| {
        let mut args = vec!["test", "run", "--cage", cage, "--account", "acc"];
        args.extend(["--model", "m1", "--results", "results.jsonl"]);
        fx.cai(&args)
    };

    let out = eval_in(&fx.cage(&["h1", "sh"]));
    assert_eq!(code(&out), 0, "{}", said(&out));
    let started = fx.caged();
    assert_eq!(started.len(), 2, "{started:?}");
    let folder = |line: &str| line.split_whitespace().next().unwrap().to_owned();
    assert_eq!(folder(&started[0]), folder(&started[1]));
    assert!(
        started[1].ends_with(" sh -c grep -qx p seenm1"),
        "{started:?}"
    );

    // What the cage does not start says nothing about the model: no result.
    fs::write(fx.path("cage-refuses"), "h1").unwrap();
    let out = eval_in(&fx.cage(&["h1", "sh"]));
    assert_eq!(code(&out), 2, "{}", said(&out));
    let results = fs::read_to_string(fx.path("results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 1);
}

#[test]
fn a_signal_before_the_slots_of_a_case_end_stops_after_them() {
    let fx = Fx::new(1);
    case(&fx, "one", false);
    case(&fx, "two", false);
    let args: Vec<&str> = EVAL.split(' ').collect();
    let out = signalled_before_its_slots_end(
        &fx,
        &args,
        "printf '%s' '{\"result\":\"ok\"}'",
        "results.jsonl",
    );
    assert_eq!(code(&out), 130, "{}", said(&out));
    let results = fs::read_to_string(fx.path("results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 1, "the second case must not start");
    let slots = String::from_utf8(fx.cai(&["quota", "list"]).stdout).unwrap();
    assert!(slots.contains("no active slots"), "{slots}");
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
            "--harnesses-dir",
            "cards",
            "--state-dir",
            "state",
            "--cases",
            "cases",
            "test",
            "run",
            "--no-cage",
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
            panic!("cai test run blocked instead of stopping on SIGINT during gate");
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
    let slots = String::from_utf8(fx.cai(&["quota", "list"]).stdout).unwrap();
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
        harnesses: cai::h::load_cards(&fx.path("cards")).unwrap(),
        launcher_dirs: [("h1".to_owned(), fx.path("bin"))].into(),
        cage: None,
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
            "result",
            "add",
            "--order-id",
            "o-join-1",
            "--verdict",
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
    let oo = fx.cai(&["result", "add", "outcome.json", "--events", "events.jsonl"]);
    assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));

    let rep = fx.cai(&[
        "result",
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
            "result",
            "add",
            "--order-id",
            oid,
            "--verdict",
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
            "result",
            "add",
            &format!("outcome-{rid}.json"),
            "--events",
            "events.jsonl",
        ]);
        assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));
    }
    let rep = fx.cai(&[
        "result",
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
        "result",
        "add",
        "outcome-rb.json",
        "--events",
        "events.jsonl",
    ]);
    assert_eq!(code(&oo), 0, "{}", String::from_utf8_lossy(&oo.stderr));
    let rep2 = fx2.cai(&[
        "result",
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

/// A quality gate names the request it was sent, and that is all it takes to see which model made
/// what well.
#[test]
fn what_a_gate_says_is_joined_to_the_model_that_did_the_work() {
    let fx = Fx::new(1);
    let out = fx.run(&["--request-id", "r-page"]);
    assert_eq!(code(&out), 0, "{}", said(&out));
    let line = |request: &str, digest: &str, result: &str| {
        let mut line = serde_json::json!({
            "event": "judged", "version": 1,
            "gate": {"name": "web/pagegate", "commit": "a".repeat(40)},
            "judge": "code",
            "piece": {"place": "web/pagegate", "type": "page/landing",
                "digest": format!("sha256:{}", digest.repeat(64))},
            "result": result,
            "request_id": request,
        });
        if result == "failed" {
            line["reasons"] = serde_json::json!([{"code": "contrast", "cause": "model"}]);
        }
        line
    };
    let outbox = fx.path("outbox");
    fs::create_dir(&outbox).unwrap();
    fs::write(
        outbox.join("1.json"),
        line("r-page", "1", "failed").to_string(),
    )
    .unwrap();
    fs::write(
        outbox.join("2.json"),
        line("r-other", "2", "passed").to_string(),
    )
    .unwrap();
    fs::write(outbox.join("3.json"), "{\"event\": \"judged\"}").unwrap();
    let add = fx.cai(&["result", "add", "outbox"]);
    // What cannot be read is named, and the rest is recorded.
    assert_eq!(code(&add), 1);
    assert_eq!(add.stdout, b"2 recorded, 0 already recorded\n");
    assert!(
        said(&add).contains("cai: outbox: not recorded: "),
        "{}",
        said(&add)
    );

    let report = fx.cai(&["result", "report", "--runs", "runs.jsonl", "--json"]);
    assert_eq!(code(&report), 0, "{}", said(&report));
    let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(report["offers"][0]["offer"], "acc/m1/a1");
    let judged = report["judged"].as_array().unwrap();
    let of = |model: serde_json::Value| judged.iter().find(|row| row["model"] == model).unwrap();
    assert_eq!(of("m1".into())["failed"], 1);
    assert_eq!(of("m1".into())["reasons"][0]["code"], "contrast");
    assert_eq!(of(serde_json::Value::Null)["passed"], 1);
    assert_eq!(report["judged_unknown_requests"], 1);

    let table = fx.cai(&["result", "report", "--runs", "runs.jsonl"]);
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains("\nWhat the quality gates say:\n"), "{table}");
    assert!(
        table.contains("1 of these lines name a request that is in no journal"),
        "{table}"
    );
}

/// The cage is set for every command where `cai` is installed. It must not count as an argument
/// that keeps a further word away.
#[test]
fn a_cage_in_the_environment_is_in_nobodys_way() {
    let fx = Fx::new(1);
    let words: [&[&str]; 4] = [
        &["offers", "free", "--json"],
        &["job", "schema"],
        &["quota", "list"],
        &["job", "plan", "--kind", "rote", "--zone", "public"],
    ];
    for args in words {
        let out = Command::new(env!("CARGO_BIN_EXE_cai"))
            .current_dir(fx.path("."))
            .env("CAI_CAGE", "/nowhere/cage")
            .args(["--harnesses-dir", "cards", "--state-dir", "state"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{args:?}: {}", said(&out));
    }
}
