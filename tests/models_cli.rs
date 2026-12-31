//! `cai models` and the list prices of `cai offers`, with a `curl` that brings small lists.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// One maker with a model of its own, a reseller, and a maker of pictures.
const MODELS_DEV: &str = r#"{
    "acme": {"doc": "https://acme.example/models", "models": {
        "big-2": {"canonical_model_id": "acme/big-2", "tool_call": true,
            "modalities": {"input": ["text", "image"], "output": ["text"]},
            "limit": {"context": 1000}, "cost": {"input": 4, "output": 20}},
        "big-2-fast": {"canonical_model_id": "acme/big-2-fast", "tool_call": true,
            "modalities": {"input": ["text"], "output": ["text"]},
            "cost": {"input": 8, "output": 40}}}},
    "resale": {"models": {
        "acme/big.2": {"canonical_model_id": "acme/big-2",
            "modalities": {"input": ["text"], "output": ["text"]},
            "cost": {"input": 0.5714, "output": 2.2857}},
        "open/small": {"canonical_model_id": "open/small", "tool_call": false,
            "modalities": {"input": ["text"], "output": ["text"]},
            "cost": {"input": 0.1, "output": 0.2}}}}
}"#;

const LITELLM: &str = r#"{
    "eu.acme.big-2-v1:0": {"litellm_provider": "bedrock", "mode": "chat",
        "input_cost_per_token": 4.4e-06, "output_cost_per_token": 2.2e-05},
    "us.acme.big-2-v1:0": {"litellm_provider": "bedrock", "mode": "chat",
        "input_cost_per_token": 4.4e-06, "output_cost_per_token": 2.2e-05},
    "fal_ai/flux/text-to-image": {"litellm_provider": "fal_ai", "mode": "image_generation",
        "output_cost_per_image": 0.04},
    "fal_ai/film": {"litellm_provider": "fal_ai", "mode": "video_generation",
        "output_cost_per_second": 0.094}
}"#;

struct Fx {
    dir: tempfile::TempDir,
}

impl Fx {
    /// One plan with `big-2` (known as `acme/big-2`), a router that is no model, and a model no
    /// list knows. `big-2` also writes our texts, and calls a tool that makes our pictures. The
    /// unknown one writes down our recordings.
    fn new() -> Self {
        let fx = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let model = |id: &str, maker: &str, more: &str| {
            format!("[[models]]\nid = \"{id}\"\nmaker = \"{maker}\"\naccess = [\"cli\"]\n{more}\n")
        };
        fx.write(
            "v/plan.toml",
            &format!(
                "title = \"P\"\n[[access]]\nid = \"cli\"\npath = \"h\"\nharness = \"claude\"\n\
                 argv = [\"claude\"]\ntimeout_secs = 30\n{}{}{}",
                model("big-2-high", "acme", "listed_as = \"acme/big-2\""),
                model("home-made", "us", ""),
                model("auto", "routed", ""),
            ),
        );
        fx.write(
            "a/main.toml",
            "title = \"A\"\nvendor = \"plan\"\nform = \"subscription\"\nzones = [\"public\"]\n\
             enabled_access = [\"cli\"]\n",
        );
        for (kind, model) in [
            ("text-generation", "big-2-high"),
            ("text-to-image", "big-2-high"),
            ("automatic-speech-recognition", "home-made"),
        ] {
            fx.write(
                &format!("p/kinds/{kind}.toml"),
                &format!(
                    "kind = \"{kind}\"\ndefault_tier = \"fast\"\n[[tiers]]\nid = \"fast\"\n\
                     [tiers.settings]\n[[tiers.candidates]]\naccount = \"main\"\n\
                     model = \"{model}\"\n"
                ),
            );
        }
        fx.write("p/order.toml", "account_order = [\"main\"]\n");
        fx.curl("cp \"$from\" \"$to\"");
        fx.write("models.dev", MODELS_DEV);
        fx.write("litellm", LITELLM);
        fx
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A `curl` that notes the address and then does `then` with `$from` and `$to`.
    fn curl(&self, then: &str) {
        self.write(
            "bin/curl",
            &format!(
                "#!/bin/sh\nwhile [ $# -gt 1 ]; do [ \"$1\" = --output ] && to=$2; shift; done\n\
                 echo \"$1\" >> {0}/asked\n\
                 case $1 in https://models.dev/*) from={0}/models.dev;; *) from={0}/litellm;; esac\n\
                 {then}\n",
                self.dir.path().display()
            ),
        );
        let program = fs::Permissions::from_mode(0o755);
        fs::set_permissions(self.path("bin/curl"), program).unwrap();
    }

    fn asked(&self) -> usize {
        fs::read_to_string(self.path("asked")).map_or(0, |asked| asked.lines().count())
    }

    fn cai(&self, args: &[&str]) -> Output {
        let old_path = std::env::var("PATH").unwrap();
        Command::new(env!("CARGO_BIN_EXE_cai"))
            .env("PATH", format!("{}:{old_path}", self.path("bin").display()))
            .args(["--vendors".into(), self.path("v")])
            .args(["--accounts".into(), self.path("a")])
            .args(["--profiles".into(), self.path("p")])
            .args(["--state-dir".into(), self.path("state")])
            .args(args)
            .output()
            .unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        let out = self.cai(args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {said}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The names of the models that fit.
    fn named(&self, args: &[&str]) -> Vec<String> {
        let found: Vec<Value> = serde_json::from_str(&self.text(args)).unwrap();
        let name = |m: &Value| m["name"].as_str().unwrap().to_owned();
        found.iter().map(name).collect()
    }
}

#[test]
fn without_a_question_it_shows_what_we_have() {
    let fx = Fx::new();
    let text = fx.text(&["models"]);
    let rows: Vec<Vec<&str>> = text
        .lines()
        .take_while(|line| !line.is_empty())
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect()
        })
        .collect();
    let ours = "main (subscription)";
    let known = [
        "acme/big-2",
        "image,text",
        "text",
        "yes",
        "1000",
        "$4 / $20",
        // The cloud that has it in two regions is one of them.
        "3",
        "-",
        ours,
    ];
    // No list knows it, and it is ours all the same: what it reads and makes is what it does for
    // us. The router is no model.
    let unknown = ["home-made", "audio", "text", "-", "-", "-", "0", "-", ours];
    assert_eq!(rows[1..], [known, unknown], "{text}");
    assert!(
        text.contains("These are ours. 5 are on the market"),
        "{text}"
    );
    assert_eq!(fx.named(&["models", "--json"]), ["acme/big-2", "home-made"]);
}

#[test]
fn the_market_is_searched_by_what_a_model_can_do_and_by_name() {
    let fx = Fx::new();
    let all = [
        "acme/big-2",
        "home-made",
        "film",
        "flux/text-to-image",
        "open/small",
        "acme/big-2-fast",
    ];
    let mut found = fx.named(&["models", "--all", "--json"]);
    // Ours stand first.
    assert_eq!(found[..2], all[..2]);
    found.sort();
    let mut all: Vec<&str> = all.into();
    all.sort_unstable();
    assert_eq!(found, all);

    let writers = fx.named(&["models", "--writes", "text", "--json"]);
    assert_eq!(
        writers,
        ["acme/big-2", "home-made", "open/small", "acme/big-2-fast"],
        "ours first, then the cheaper"
    );
    assert_eq!(
        fx.named(&["models", "--reads", "image,text", "--json"]),
        ["acme/big-2"]
    );
    assert_eq!(
        fx.named(&["models", "--tools", "--ours", "--json"]),
        ["acme/big-2"]
    );
    // By our own name for it as well.
    assert_eq!(
        fx.named(&["models", "big", "HIGH", "--json"]),
        ["acme/big-2"]
    );
    // The whole name means that model, not all that are named after it; `--all` shows them too.
    assert_eq!(fx.named(&["models", "Big 2", "--json"]), ["acme/big-2"]);
    let with_all = fx.named(&["models", "big-2", "--all", "--json"]);
    assert_eq!(with_all, ["acme/big-2", "acme/big-2-fast"]);

    let nothing = fx.cai(&["models", "gigantic"]);
    assert_eq!(nothing.status.code(), Some(2));
    let said = String::from_utf8_lossy(&nothing.stderr);
    assert!(
        said.contains("no model fits, among 5 on the market"),
        "{said}"
    );
}

#[test]
fn one_model_is_shown_with_everyone_who_sells_it() {
    let fx = Fx::new();
    let gate = |id: &str, result: &str, more: &str| {
        format!(
            r#"{{"event":"judged","version":1,"ts":1798634474,"gate":{{"name":"g","commit":"{}"}},"judge":"code","piece":{{"place":"cgs","type":"text.letter","digest":"sha256:{}","id":"{id}"}},"result":"{result}","request_id":"{id}","made_by":{{"maker":"acme","model":"big-2-high"}}{more}}}"#,
            id.repeat(40),
            id.repeat(64)
        )
    };
    let failed = r#","reasons":[{"code":"too_long","cause":"model"}]"#;
    let lines = [gate("a", "passed", ""), gate("b", "failed", failed)];
    fx.write("judged.jsonl", &lines.join("\n"));
    let file = fx.path("judged.jsonl");
    fx.text(&["result", "add", file.to_str().unwrap()]);
    fx.write(
        "farm.toml",
        "[[allowance]]\nvendor = \"Generous\"\nurl = \"https://generous.example\"\n\
         what = \"acme/big-2:free, and others\"\nlimits = \"5 a day\"\nclaim = \"none\"\n\
         renewal = \"daily\"\nexpires = \"\"\ntrains_on_prompts = \"no\"\nkinds = [\"text\"]\n\
         source_url = \"https://generous.example\"\nread_on = \"2026-12-20\"\n",
    );
    let farm = fx.path("farm.toml");
    let text = fx.text(&["--farm", farm.to_str().unwrap(), "models", "big-2"]);
    let lines: Vec<String> = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    let has = |line: &str| assert!(lines.iter().any(|l| l == line), "no {line:?} in\n{text}");
    has("acme/big-2");
    has("price $4 / $20");
    has("ours main as big-2-high (subscription)");
    has("judged cgs text.letter: 1 of 2 passed");
    has("Generous daily none 5 a day https://generous.example");
    has("resale acme/big.2 $0.571 / $2.29 -");
    has("acme big-2 $4 / $20 https://acme.example/models");
    has("amazon-bedrock eu.acme.big-2-v1:0 and 1 more $4.4 / $22 -");
    has("1 more fit: add --all.");
}

#[test]
fn pictures_cost_by_the_piece_and_a_tool_of_ours_that_makes_them_is_named() {
    let fx = Fx::new();
    let text = fx.text(&["models", "--writes", "image"]);
    assert!(text.contains("~$0.04 a picture"), "{text}");
    let tool = "Also made by main, with a tool that does not say which model it uses: \
                `cai offers --kind text-to-image`.";
    assert!(text.contains(tool), "{text}");
    let films = fx.text(&["models", "--writes", "video"]);
    assert!(films.contains("~$0.094 a second"), "{films}");
    assert!(!films.contains("Also made by"), "{films}");
}

#[test]
fn the_lists_are_fetched_once_a_day_and_an_old_copy_serves_without_the_network() {
    let fx = Fx::new();
    fx.text(&["models"]);
    fx.text(&["models", "--all"]);
    assert_eq!(fx.asked(), 2, "both lists, once");

    // Make the copy two days old.
    let file = fx.path("state/market.json");
    let mut copy: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let old = copy["fetched_epoch"].as_u64().unwrap() - 2 * 24 * 3600;
    copy["fetched_epoch"] = old.into();
    fs::write(&file, copy.to_string()).unwrap();
    fx.curl("echo 'curl: (6) no such host' >&2; exit 6");
    let out = fx.cai(&["models"]);
    assert!(out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("no such host; these are the prices of an older copy"),
        "{said}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("$4 / $20"));

    fs::remove_file(&file).unwrap();
    let out = fx.cai(&["models"]);
    assert_eq!(out.status.code(), Some(2));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("cannot fetch https://"), "{said}");
    assert!(!file.exists());
}

#[test]
fn lists_that_cannot_be_kept_are_shown_all_the_same() {
    let fx = Fx::new();
    fs::create_dir_all(fx.path("state/market.json/in-the-way")).unwrap();
    let out = fx.cai(&["models"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("cannot keep the price list"), "{said}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("$4 / $20"));
}

#[test]
fn offers_name_the_list_price_and_never_wait_for_the_network() {
    let fx = Fx::new();
    let price = |kind: &str| {
        let text = fx.text(&["offers", "--kind", kind, "--json"]);
        let offers: Vec<Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(offers.len(), 1, "{text}");
        offers[0].get("list_price").cloned()
    };
    assert_eq!(price("text-generation"), None);
    let out = fx.cai(&["offers"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("`cai models` fetches them"));
    assert_eq!(fx.asked(), 0);

    fx.text(&["models"]);
    let listed = serde_json::json!({"tokens": {"read": "4", "written": "20"}, "by_maker": true});
    assert_eq!(price("text-generation"), Some(listed));
    // What calls the tool that makes the pictures says nothing about their price.
    assert_eq!(price("text-to-image"), None);
    let text = fx.text(&["offers"]);
    assert!(
        text.contains("$4 / $20") && text.contains("list $: "),
        "{text}"
    );
}

#[test]
fn a_report_counts_the_tokens_at_the_list_price_and_not_as_the_harness_does() {
    let fx = Fx::new();
    let run = |kind: &str, model: &str| {
        format!(
            r#"{{"ts":1,"kind":"{kind}","bucket":"b","account":"main","source":"s","model":"{model}","attempt":1,"pass":true,"seconds":1.0,"tokens_in":1000,"tokens_out":100,"tokens_cached":0,"cost":9.0}}"#
        )
    };
    let runs = [
        run("text-generation", "big-2-high"),
        run("text-generation", "home-made"),
        run("text-to-image", "big-2-high"),
    ];
    fx.write("state/runs.jsonl", &runs.join("\n"));
    let costs = || {
        let report: Value =
            serde_json::from_str(&fx.text(&["result", "report", "--json"])).unwrap();
        let rows = report["offers"].as_array().unwrap().iter();
        let cost = |row: &Value| {
            let name = format!("{} {}", row["kind"].as_str()?, row["model"].as_str()?);
            Some((name, row["cost_per_passed_gate"].as_f64()))
        };
        let costs: std::collections::BTreeMap<_, _> = rows.filter_map(cost).collect();
        (costs, report["list_prices_of"].is_string())
    };
    let (unknown, has_prices) = costs();
    assert!(
        unknown.values().all(Option::is_none) && !has_prices,
        "{unknown:?}"
    );
    let out = fx.cai(&["result", "report"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("`cai models` fetches them"));

    fx.text(&["models"]);
    let (known, has_prices) = costs();
    assert!(has_prices);
    let cost = known["text-generation big-2-high"].unwrap();
    assert!(
        (cost - 0.006).abs() < 1e-12,
        "1000 read at $4, 100 written at $20: {cost}"
    );
    // No list has the one, and what the other called to make the picture has another price.
    assert_eq!(known["text-generation home-made"], None);
    assert_eq!(known["text-to-image big-2-high"], None);
    assert!(fx.text(&["result", "report"]).contains("$0.006"));
}
