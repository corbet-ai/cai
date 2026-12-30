//! Step 3 regression tests:
//! 1. Concurrent `cai job climb` settlements on a metered multi-lane pool never poison `observe-cache.json`.
//! 2. Source quota refusals (`provider.quota` JSON event, launcher immediate refusal) mark the
//!    offer exhausted until reset or declared `retry_after_secs`, skipping it without spending an
//!    attempt, and recovering after expiry.
//! 3. Offer floors are enforced as data on `m` (matching) and `s` (admission under `state.lock`).
//! 4. the embedded `agy` card matches verified models, each orchestrator with its own launch.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use cai::m::{Catalog, Decision, Order, OrderType, PriceLimit, Zone, match_order};
use cai::o::{MeterKind, ObservationStatus, PoolObservation, WindowReading};
use cai::s::{HolderProcess, Ledger, PoolFloor, SlotError, TakeOutcome, TakeRequest};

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

fn minimal_card(harness: &str, binary: &str, launch_id: &str, output: &str) -> String {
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
notes = "step3 stub card"

[[launches]]
id = "{launch_id}"
maker = "mk1"
argv = ["{binary}", "--model", "{{model}}"]
brief_via = "stdin"
output = "{output}"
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

/// The example accounts and profiles, with the vendors that are built in.
fn examples() -> Catalog {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let (accounts, profiles) = (dir.join("accounts"), dir.join("profiles"));
    Catalog::declared(None, Some(&accounts), Some(&profiles)).unwrap()
}

fn two_offer_fixture(
    dir: &Path,
    first_output: &str,
    first_script: &str,
    second_script: &str,
    retry_after_secs: u64,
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

    write_exe(&bin.join("firstbin"), first_script);
    write_exe(&bin.join("secondbin"), second_script);
    fs::write(
        cards.join("first.toml"),
        minimal_card("first", "firstbin", "first-run", first_output),
    )
    .unwrap();
    fs::write(
        cards.join("second.toml"),
        minimal_card("second", "secondbin", "second-run", "claude-json"),
    )
    .unwrap();
    fs::write(
        v.join("vend.toml"),
        format!(
            r#"
title = "V"
[[access]]
id = "a1"
harness = "first"
path = "h"
output = "text"
lanes = 2
retry_after_secs = {retry_after_secs}
timeout_secs = 1800
argv = ["firstbin", "--model", "{{model}}"]
brief_via = "stdin"
[[access]]
id = "a2"
harness = "second"
path = "h"
output = "claude-json"
lanes = 2
timeout_secs = 1800
argv = ["secondbin", "--model", "{{model}}"]
brief_via = "stdin"
[[models]]
id = "m1"
maker = "mk1"
access = ["a1"]
quota_group = "g1"
[[models]]
id = "m2"
maker = "mk1"
access = ["a2"]
quota_group = "g2"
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
enabled_access = ["a1", "a2"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
[[pools]]
id = "acc1/g2"
quota_groups = ["g2"]
unit = "percent"
capacity = 100.0
protected_reserve = 0.0
unmetered = true
"#,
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
[[tiers.candidates]]
account = "acc1"
model = "m2"
"#,
    )
    .unwrap();
    (v, a, dir.join("p"), cards, bin)
}

#[test]
fn three_concurrent_cai_runs_on_metered_multi_lane_pool_all_pass_and_cache_stays_ok() {
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v");
    let a = dir.path().join("a");
    let p = dir.path().join("p/kinds");
    let cards = dir.path().join("h/cards");
    let bin = dir.path().join("bin");
    let state = dir.path().join("state");
    let brief = dir.path().join("brief.txt");
    let runs = dir.path().join("runs.jsonl");
    fs::create_dir_all(&v).unwrap();
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&p).unwrap();
    fs::create_dir_all(&cards).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::write(&brief, "work").unwrap();

    write_exe(
        &bin.join("stubbin"),
        "#!/usr/bin/env bash\ncat > /dev/null\nsleep 0.2\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}'\n",
    );
    write_exe(
        &bin.join("obsbin"),
        "#!/usr/bin/env bash\nsleep 0.15\nprintf 'G1\\tWeekly Limit Remaining\\t85%%\\t2099-01-01T00:00:00Z\\nG1\\tFive Hour Limit Remaining\\t70%%\\t2099-01-01T00:00:00Z\\n'\n",
    );
    fs::write(
        cards.join("stub.toml"),
        minimal_card("stub", "stubbin", "stub-run", "claude-json"),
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
lanes = 4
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
form = "subscription"
zones = ["public"]
enabled_access = ["a1"]
[[pools]]
id = "acc1/g1"
quota_groups = ["g1"]
unit = "percent"
capacity = 100.0
protected_reserve = 10.0
[pools.observer]
kind = "agy-usage"
group = "G1"
argv = ["{}"]
"#,
            bin.join("obsbin").display()
        ),
    )
    .unwrap();
    fs::write(
        dir.path().join("p/order.toml"),
        "account_order = [\"acc1\"]\n",
    )
    .unwrap();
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

    // Pre-populate fresh cache so all 3 workers enter the run and settle concurrently.
    let obs_init = Command::new(CAI_BIN)
        .args(["--vendors", v.to_str().unwrap()])
        .args(["--accounts", a.to_str().unwrap()])
        .args(["--profiles", dir.path().join("p").to_str().unwrap()])
        .args(["--state-dir", state.to_str().unwrap()])
        .args(["quota", "--json"])
        .output()
        .unwrap();
    assert!(obs_init.status.success());

    let mut children = Vec::new();
    for i in 0..3 {
        let work = dir.path().join(format!("w-{i}"));
        fs::create_dir_all(&work).unwrap();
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
                "act",
                "--brief",
                brief.to_str().unwrap(),
                "--gate",
                "true",
                "--dir",
                work.to_str().unwrap(),
                "--runs",
                runs.to_str().unwrap(),
                "--order-id",
                &format!("o-s3-conc-{i}"),
                "--max-age",
                "60",
            ])
            .spawn()
            .unwrap();
        children.push(child);
    }

    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "concurrent metered run failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cached = cai::o::read_cached_pool(&state, "acc1/g1", now_secs())
        .unwrap()
        .expect("pool entry must exist");
    assert_eq!(
        cached.status,
        ObservationStatus::Ok,
        "concurrent settlements poisoned cache: {cached:?}"
    );
    assert_eq!(cached.left, Some(70.0));
}

#[test]
fn opencode_provider_quota_marks_exhausted_and_skips_without_spending_attempt() {
    for (name, with_reset) in [("with_reset", true), ("without_reset", false)] {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("first.calls");
        let first_script = if with_reset {
            format!(
                "#!/usr/bin/env bash\ncat > /dev/null\necho 1 >> {}\nprintf '%s\\n' '{{\"type\":\"error\",\"error\":{{\"type\":\"provider.quota\",\"data\":{{\"resets_at\":\"2099-01-01T00:00:00Z\"}}}}}}'\nexit 1\n",
                calls.display()
            )
        } else {
            format!(
                "#!/usr/bin/env bash\ncat > /dev/null\necho 1 >> {}\nprintf '%s\\n' '{{\"type\":\"error\",\"error\":{{\"type\":\"provider.quota\"}}}}'\nexit 1\n",
                calls.display()
            )
        };
        let second_script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n";
        let (v, a, p, cards, bin) = two_offer_fixture(
            dir.path(),
            "opencode-json",
            &first_script,
            second_script,
            600,
        );
        let state = dir.path().join("state");
        let brief = dir.path().join("brief.txt");
        let work = dir.path().join("work");
        let runs = dir.path().join("runs.jsonl");
        fs::write(&brief, "work").unwrap();
        fs::create_dir_all(&work).unwrap();

        // Order 1: hits provider.quota on firstbin, steps up to secondbin and passes.
        let o1 = Command::new(CAI_BIN)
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
                "act",
                "--brief",
                brief.to_str().unwrap(),
                "--gate",
                "true",
                "--dir",
                work.to_str().unwrap(),
                "--runs",
                runs.to_str().unwrap(),
                "--order-id",
                "o-q1",
            ])
            .output()
            .unwrap();
        assert!(
            o1.status.success(),
            "{name}: order 1 failed: {}",
            String::from_utf8_lossy(&o1.stderr)
        );
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);

        // Order 2: MUST skip exhausted acc1/m1/a1 without spawning firstbin!
        let o2 = Command::new(CAI_BIN)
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
                "act",
                "--brief",
                brief.to_str().unwrap(),
                "--gate",
                "true",
                "--dir",
                work.to_str().unwrap(),
                "--runs",
                runs.to_str().unwrap(),
                "--order-id",
                "o-q2",
            ])
            .output()
            .unwrap();
        assert!(
            o2.status.success(),
            "{name}: order 2 failed: {}",
            String::from_utf8_lossy(&o2.stderr)
        );
        assert_eq!(
            fs::read_to_string(&calls).unwrap().lines().count(),
            1,
            "{name}: exhausted offer must be skipped without spending an attempt"
        );
        let o2_out = String::from_utf8_lossy(&o2.stdout);
        assert!(!o2_out.contains("acc1/m1/a1"), "{name}: {o2_out}");
        assert!(o2_out.contains("acc1/m2/a2"), "{name}: {o2_out}");

        // Verify persisted exhaustion window in observe-cache.json.
        let disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
                .unwrap();
        let ex = &disk["exhausted_offers"]["acc1/m1/a1"];
        assert_eq!(ex["reason"].as_str(), Some("quota_exceeded"), "{disk}");
        let until = ex["until_epoch"].as_u64().unwrap();
        if with_reset {
            assert_eq!(until, 4_070_908_800, "{disk}");
        } else {
            let now = now_secs();
            assert!(until > now + 500 && until <= now + 610, "{disk}");
        }
    }
}

#[test]
fn launcher_immediate_refusal_marks_exhausted_and_recovers_after_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("first.calls");
    let first_script = format!(
        "#!/usr/bin/env bash\ncat > /dev/null\necho 1 >> {}\necho 'refused: quota exhausted' >&2\nexit 1\n",
        calls.display()
    );
    let second_script = "#!/usr/bin/env bash\ncat > /dev/null\nprintf '%s' '{\"result\":\"ok\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n";
    let (v, a, p, cards, bin) =
        two_offer_fixture(dir.path(), "text", &first_script, second_script, 600);
    let state = dir.path().join("state");
    let brief = dir.path().join("brief.txt");
    let work = dir.path().join("work");
    let runs = dir.path().join("runs.jsonl");
    fs::write(&brief, "work").unwrap();
    fs::create_dir_all(&work).unwrap();

    // Order 1: refused -> exhausted for 2s.
    let o1 = Command::new(CAI_BIN)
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
            "act",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-ref1",
        ])
        .output()
        .unwrap();
    assert!(o1.status.success());
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);

    // Immediate Order 2: skips firstbin.
    let o2 = Command::new(CAI_BIN)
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
            "act",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-ref2",
        ])
        .output()
        .unwrap();
    assert!(o2.status.success());
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 1);

    let disk_before: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
            .unwrap();
    let until_before = disk_before["exhausted_offers"]["acc1/m1/a1"]["until_epoch"]
        .as_u64()
        .unwrap();
    assert!(until_before > now_secs() + 500, "{disk_before}");

    // Deterministically expire exhaustion instead of sleeping against a short wall-clock window.
    Ledger::new(state.clone())
        .mark_offer_exhausted("acc1/m1/a1", 1, 0, cai::o::ErrorKind::QuotaExceeded)
        .unwrap();
    let o3 = Command::new(CAI_BIN)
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
            "act",
            "--brief",
            brief.to_str().unwrap(),
            "--gate",
            "true",
            "--dir",
            work.to_str().unwrap(),
            "--runs",
            runs.to_str().unwrap(),
            "--order-id",
            "o-ref3",
        ])
        .output()
        .unwrap();
    assert!(o3.status.success());
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
    let disk_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state.join("observe-cache.json")).unwrap())
            .unwrap();
    let until_after = disk_after["exhausted_offers"]["acc1/m1/a1"]["until_epoch"]
        .as_u64()
        .unwrap();
    assert!(until_after > now_secs() + 500, "{disk_after}");
}

#[test]
fn neon_floors_enforce_planning_thresholds_and_allow_other_kinds() {
    let cat = examples();
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().to_path_buf());
    let now = now_secs();
    let now_ts = cai::o::time::format_rfc3339(now);

    let make_obs = |week: Option<f64>, five_hour: Option<f64>| -> Vec<PoolObservation> {
        let mut windows = Vec::new();
        if let Some(w) = week {
            windows.push(WindowReading {
                label: "example-google/gemini-models#1".into(),
                meter: Some(MeterKind::Week),
                left: Some(w),
                resets_at: Some("2099-01-01T00:00:00Z".into()),
            });
        }
        if let Some(f) = five_hour {
            windows.push(WindowReading {
                label: "example-google/gemini-models#2".into(),
                meter: Some(MeterKind::FiveHour),
                left: Some(f),
                resets_at: Some("2099-01-01T00:00:00Z".into()),
            });
        }
        vec![
            PoolObservation {
                account: "example-google".into(),
                vendor: "google".into(),
                pool: "example-google/gemini-models".into(),
                unit: "percent".into(),
                capacity: 100.0,
                protected_reserve: 15.0,
                left: week.into_iter().chain(five_hour).reduce(f64::min),
                resets_at: Some("2099-01-01T00:00:00Z".into()),
                observed_at: now_ts.clone(),
                age_secs: 0,
                source: "agy-usage".into(),
                status: ObservationStatus::Ok,
                windows: windows.clone(),
                error: None,
            },
            PoolObservation {
                account: "example-gateway".into(),
                vendor: "google-pilot".into(),
                pool: "example-gateway/plan".into(),
                unit: "percent".into(),
                capacity: 100.0,
                protected_reserve: 15.0,
                left: week.into_iter().chain(five_hour).reduce(f64::min),
                resets_at: Some("2099-01-01T00:00:00Z".into()),
                observed_at: now_ts.clone(),
                age_secs: 0,
                source: "agy-usage".into(),
                status: ObservationStatus::Ok,
                windows,
                error: None,
            },
        ]
    };

    let planning_order = Order {
        kind: "planning".into(),
        tier: Some("standard".into()),
        order_type: OrderType::ThisTierWait,
        deadline: None,
        zone: Zone::Private,
        price_limit: PriceLimit::Any,
        tools: true,
        min_context_tokens: None,
        inputs: Vec::new(),
        exclude_makers: vec!["anthropic".into()],
        not_maker: None,
        runnable_only: true,
        units: 1.0,
        holder: "t".into(),
    };

    // week=71, five-hour=26 -> strictly above both floors -> Neon allowed!
    let p_ok = match_order(
        &cat,
        &planning_order,
        &make_obs(Some(71.0), Some(26.0)),
        &ledger,
        now,
    )
    .unwrap();
    assert!(
        matches!(p_ok.decision, Decision::Take { ref model, .. } if model.contains("neon")),
        "expected Neon Take at week=71/5h=26, got {:?}",
        p_ok.decision
    );

    // week=70 (boundary, NOT strictly above 70) -> blocked!
    let p_wk_eq = match_order(
        &cat,
        &planning_order,
        &make_obs(Some(70.0), Some(80.0)),
        &ledger,
        now,
    )
    .unwrap();
    assert!(
        !matches!(p_wk_eq.decision, Decision::Take { .. }),
        "week=70 must be blocked by >70 floor: {:?}",
        p_wk_eq.decision
    );

    // five-hour=25 (boundary, NOT strictly above 25) -> blocked!
    let p_5h_eq = match_order(
        &cat,
        &planning_order,
        &make_obs(Some(90.0), Some(25.0)),
        &ledger,
        now,
    )
    .unwrap();
    assert!(
        !matches!(p_5h_eq.decision, Decision::Take { .. }),
        "five-hour=25 must be blocked by >25 floor: {:?}",
        p_5h_eq.decision
    );

    // Missing week meter -> fail-closed unknown (NoEligible)!
    let p_missing = match_order(
        &cat,
        &planning_order,
        &make_obs(None, Some(80.0)),
        &ledger,
        now,
    )
    .unwrap();
    assert!(
        matches!(p_missing.decision, Decision::NoEligible { .. }),
        "missing week meter must fail closed: {:?}",
        p_missing.decision
    );

    // Other kind (agentic-coding) still allowed at week=60, five-hour=20!
    let code_order = Order {
        kind: "agentic-coding".into(),
        tier: Some("standard".into()),
        order_type: OrderType::ThisTierWait,
        deadline: None,
        zone: Zone::Private,
        price_limit: PriceLimit::Any,
        tools: true,
        min_context_tokens: None,
        inputs: Vec::new(),
        exclude_makers: vec!["anthropic".into(), "deepseek".into(), "muse".into()],
        not_maker: None,
        runnable_only: true,
        units: 1.0,
        holder: "t".into(),
    };
    let p_code = match_order(
        &cat,
        &code_order,
        &make_obs(Some(60.0), Some(20.0)),
        &ledger,
        now,
    )
    .unwrap();
    assert!(
        matches!(p_code.decision, Decision::Take { .. }),
        "agentic-coding must ignore planning floor: {:?}",
        p_code.decision
    );
}

#[test]
fn slot_ledger_enforces_offer_exhaustion_and_meter_floors_under_lock() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(dir.path().to_path_buf());
    let now = now_secs();
    let obs = PoolObservation {
        account: "example-google".into(),
        vendor: "google".into(),
        pool: "example-google/gemini-models".into(),
        unit: "percent".into(),
        capacity: 100.0,
        protected_reserve: 15.0,
        left: Some(60.0),
        resets_at: Some("2099-01-01T00:00:00Z".into()),
        observed_at: cai::o::time::format_rfc3339(now),
        age_secs: 0,
        source: "agy-usage".into(),
        status: ObservationStatus::Ok,
        windows: vec![
            WindowReading {
                label: "example-google/gemini-models#1".into(),
                meter: Some(MeterKind::Week),
                left: Some(70.0),
                resets_at: None,
            },
            WindowReading {
                label: "example-google/gemini-models#2".into(),
                meter: Some(MeterKind::FiveHour),
                left: Some(60.0),
                resets_at: None,
            },
        ],
        error: None,
    };
    ledger.publish_observations(&[obs]).unwrap();

    let mk = |floors: Vec<PoolFloor>| TakeRequest {
        pool: "example-google/gemini-models".into(),
        units: 1.0,
        holder: "h1".into(),
        capacity: 100.0,
        protected_reserve: 15.0,
        max_age_secs: 900,
        unmetered: false,
        process: HolderProcess::current().unwrap(),
        offer_key: "example-google/gemini-4-neon-high/agy-cli".into(),
        lanes: 4,
        order_id: "o-floor".into(),
        attempt: 1,
        floors,
    };

    let floor_refused = ledger
        .take(&mk(vec![PoolFloor {
            meter: MeterKind::Week,
            min_percent: 70.0,
        }]))
        .unwrap();
    assert!(
        matches!(
            floor_refused,
            TakeOutcome::Refused(SlotError::BelowFloor {
                meter: MeterKind::Week,
                ..
            })
        ),
        "{floor_refused:?}"
    );

    ledger
        .mark_offer_exhausted(
            "example-google/gemini-4-neon-high/agy-cli",
            now + 600,
            now,
            cai::o::ErrorKind::QuotaExceeded,
        )
        .unwrap();
    let ex_refused = ledger.take(&mk(vec![])).unwrap();
    assert!(
        matches!(
            ex_refused,
            TakeOutcome::Refused(SlotError::OfferExhausted { .. })
        ),
        "{ex_refused:?}"
    );

    // Injected-clock expiry recovery check (no wall-clock sleep).
    let ex_still = ledger.take_with_clock(&mk(vec![]), || now + 599).unwrap();
    assert!(
        matches!(
            ex_still,
            TakeOutcome::Refused(SlotError::OfferExhausted { .. })
        ),
        "{ex_still:?}"
    );
    let ex_expired = ledger.take_with_clock(&mk(vec![]), || now + 600).unwrap();
    assert!(
        matches!(ex_expired, TakeOutcome::Granted(_)),
        "{ex_expired:?}"
    );
}

#[test]
fn agy_card_covers_verified_models_and_tells_the_orchestrators_apart() {
    let cards = cai::h::embedded_cards().unwrap();
    let agy = cards.iter().find(|c| c.harness == "agy").unwrap();
    let cat = examples();
    let offers = cat.derive_offers();
    for model_id in [
        "gemini-4-neon-high",
        "gemini-4-neon-xhigh",
        "gemini-4-hydrogen-low",
        "gemini-4-hydrogen-high",
        "gemini-4-hydrogen-xhigh",
        "gemini-4-carbon-medium",
        "gemini-4-carbon-high",
        "gemini-helium-low",
        "gemini-helium-medium",
        "gemini-helium-high",
        "gemini-helium-xhigh",
        "claude-sonnet-5-5-low",
        "claude-opus-5-5-low",
        "claude-opus-5-5-medium",
    ] {
        let offer = offers
            .iter()
            .find(|o| o.account == "example-google" && o.model == model_id)
            .unwrap();
        assert!(
            cai_m::launch_for(agy, &offer.access_id, &offer.model).is_some(),
            "missing launch for {model_id}"
        );
    }
    for (model, launch) in [
        ("gemini-pro-orchestrator", "agy-carbon-team"),
        ("gemini-pro-orchestrator-neon", "agy-neon-team"),
    ] {
        let offer = offers
            .iter()
            .find(|o| o.account == "example-google" && o.model == model)
            .unwrap();
        let picked = cai_m::launch_for(agy, &offer.access_id, &offer.model);
        let picked = picked.map(|l| l.id.as_str());
        assert_eq!(picked, Some(launch));
    }
}
