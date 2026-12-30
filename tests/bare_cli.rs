//! What an installed `cai` does before anybody has declared anything, and with the examples.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

/// A machine with nothing on it but the program and, if asked for, some settings.
struct Machine(tempfile::TempDir);

impl Machine {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn settings(&self) -> PathBuf {
        self.0.path().join("cai")
    }

    fn cai(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cai"))
            .args(args)
            .current_dir(self.0.path())
            .env_clear()
            .env("XDG_CONFIG_HOME", self.0.path())
            .env("XDG_STATE_HOME", self.0.path().join("state"))
            .output()
            .unwrap()
    }

    /// What it prints for programs.
    fn json(&self, args: &[&str]) -> Vec<Value> {
        let out = self.cai(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// What it says when it refuses.
    fn refusal(&self, args: &[&str]) -> String {
        let out = self.cai(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[test]
fn what_is_the_same_for_everybody_comes_with_the_program() {
    let machine = Machine::new();

    let kinds = machine.json(&["kinds", "--json"]);
    assert_eq!(kinds.len(), cai::p::built_in_kinds().unwrap().len());
    let acts = machine.json(&["kinds", "--shape", "act", "--json"]);
    assert!(!acts.is_empty() && acts.iter().all(|kind| kind["shape"] == "act"));
    machine.refusal(&["kinds", "--shape", "bogus"]);

    let rules = machine.cai(&["prompt", "rules"]);
    assert!(rules.status.success() && !rules.stdout.is_empty());

    let cases = machine.cai(&["test", "list"]);
    let cases = String::from_utf8(cases.stdout).unwrap();
    for case in ["decide-mail-20", "rote-fix-duration"] {
        assert!(cases.contains(case), "{cases}");
    }
}

#[test]
fn without_an_account_it_is_said_where_one_is_declared() {
    let machine = Machine::new();
    let accounts = machine.settings().join("accounts");
    for args in [
        &["offers"][..],
        &["quota"],
        &["job", "plan", "--kind", "act", "--zone", "public"],
    ] {
        let said = machine.refusal(args);
        assert!(said.contains(accounts.to_str().unwrap()), "{said}");
    }
}

/// They are what a newcomer starts from.
#[test]
fn the_examples_are_settings_that_work() {
    let machine = Machine::new();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    copy(&examples, &machine.settings());

    for kind in std::fs::read_dir(examples.join("profiles/kinds")).unwrap() {
        let file = kind.unwrap().path();
        let kind = file.file_stem().unwrap().to_str().unwrap();
        let offers = machine.json(&["offers", "--kind", kind, "--json"]);
        assert_eq!(offers[0]["account"], "example-free", "{kind}");
    }

    // A kind of work that exists and that nobody is declared for, and a word that is none.
    let said = machine.refusal(&["offers", "--kind", "text-to-video"]);
    assert!(said.contains("nothing is offered yet") && said.contains("planning"));
    let said = machine.refusal(&["offers", "--kind", "bogus"]);
    assert!(said.contains("unknown kind"), "{said}");

    // A kind of work of one's own is one more, and what is built in goes on working.
    let own = "[[kind]]\nid = \"poem\"\nlabel = \"Poem\"\nshape = \"generate\"\norigin = \"ours\"\n\
               modalities_in = [\"text\"]\nmodalities_out = [\"text\"]\nwhy = \"Verses.\"\n";
    std::fs::write(machine.settings().join("profiles/kinds.toml"), own).unwrap();
    let kinds = machine.json(&["kinds", "--json"]);
    assert_eq!(kinds.len(), cai::p::built_in_kinds().unwrap().len() + 1);
    assert!(machine.cai(&["prompt", "rules"]).status.success());
}
