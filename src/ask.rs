//! The short form of `cai job`: an order in flags instead of a request file.
//!
//! A request file has twelve fields that must be there, four of them ids and one a hash. That is
//! right for a program that keeps its own books, and too much for somebody with one text to be
//! worked on. Here a few flags are made into the same request, so both forms pass the same checks
//! and leave the same lines in the journal and the same result.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use cai_m::Zone;
use serde_json::{Value, json};

use crate::job::sha256_hex;
use crate::job_files::{known_types, media_type_of};

/// What the flags say.
#[derive(Debug, Clone)]
pub struct Ask {
    pub kind: String,
    pub zone: Zone,
    /// The file that says what is to be done; `-` is standard input.
    pub brief: PathBuf,
    /// Files the model is given besides, each `FILE` or `FILE=what it is for`.
    pub inputs: Vec<String>,
    pub tier: Option<String>,
    pub model: Option<String>,
    pub exclude_makers: Vec<String>,
    pub seed: Option<u64>,
    /// Media types of files that must come back, any of them. Empty: the answer is text.
    pub want: Vec<String>,
    pub count: Option<u64>,
    pub aspect: Option<String>,
    pub min_width: Option<u64>,
}

/// A file that goes with an order: its path in the request, media type, role and bytes.
pub(crate) type InputFile = (String, String, String, Vec<u8>);

/// The files of an order, read once: what was checked is what the model gets.
pub(crate) struct Files {
    pub(crate) brief: Vec<u8>,
    pub(crate) inputs: Vec<InputFile>,
}

impl Ask {
    /// The request these flags stand for, with its files. All ids come from the id of the job.
    pub(crate) fn request(self, job_id: &str) -> Result<(Value, Files)> {
        // The most natural slip is to give the text itself.
        let brief = read(&self.brief)
            .map_err(|e| anyhow!("{e:#}; --brief names a file, and \"-\" is standard input"))?;
        if brief.iter().all(u8::is_ascii_whitespace) {
            bail!("the brief is empty");
        }
        let mut inputs: Vec<InputFile> = Vec::new();
        for said in &self.inputs {
            let input = input(said)?;
            // They lie side by side in the folder of the model.
            if inputs.iter().any(|(name, ..)| *name == input.0) {
                bail!("two inputs are called {}: give one another name", input.0);
            }
            inputs.push(input);
        }
        let mut request = json!({
            "version": 1,
            "request_id": format!("r-{}", job_id.strip_prefix("o-").unwrap_or(job_id)),
            "order_id": job_id,
            "slice_id": job_id,
            "item_id": job_id,
            "step": "build",
            "kind": self.kind,
            "wait": "now-any-tier",
            "zone": self.zone.as_str(),
            "exclude_makers": self.exclude_makers,
            "exclude_sessions": [],
            "brief": {"path": "brief.md", "sha256": sha256_hex(&brief)},
            "inputs": inputs
                .iter()
                .map(|(name, media_type, role, bytes)| json!({
                    "path": name,
                    "sha256": sha256_hex(bytes),
                    "media_type": media_type,
                    "role": role,
                }))
                .collect::<Vec<_>>(),
        });
        // Only what was said: an empty wish would be a wish.
        let mut say = |field: &str, value: Option<Value>| {
            if let Some(value) = value {
                request[field] = value;
            }
        };
        say("tier", self.tier.map(Value::from));
        say("model", self.model.map(Value::from));
        say("seed", self.seed.map(Value::from));
        if self.want.is_empty() {
            if self.count.is_some() || self.aspect.is_some() || self.min_width.is_some() {
                bail!(
                    "--count, --aspect and --min-width describe files: say with --want of which \
                     type ({})",
                    known_types()
                );
            }
        } else {
            let mut want = json!({
                "media_types": self.want,
                "count": self.count.unwrap_or(1),
            });
            if let Some(aspect) = self.aspect {
                want["aspect"] = aspect.into();
            }
            if let Some(pixels) = self.min_width {
                want["min_width"] = pixels.into();
            }
            request["want"] = want;
        }
        Ok((request, Files { brief, inputs }))
    }
}

/// `FILE`, or `FILE=what it is for`. A file whose own name has a `=` in it is found first.
fn input(said: &str) -> Result<InputFile> {
    let cut = said
        .match_indices('=')
        .map(|(at, _)| (&said[..at], said[at + 1..].trim()))
        .find(|(path, _)| Path::new(path).exists());
    let (path, role) = match cut {
        Some((path, role)) if !Path::new(said).exists() && !role.is_empty() => (path, role),
        _ => (said, "input"),
    };
    let path = Path::new(path);
    if path.is_dir() {
        bail!("{} is a folder: name the files in it", path.display());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{} has no name that can be passed on", path.display()))?;
    let bytes = read(path)?;
    let media_type = media_type_of(path, &bytes).to_owned();
    Ok((name.to_owned(), media_type, role.to_owned(), bytes))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    if path == Path::new("-") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .context("cannot read standard input")?;
        return Ok(bytes);
    }
    std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(brief: PathBuf) -> Ask {
        Ask {
            kind: "text-generation".into(),
            zone: Zone::Public,
            brief,
            inputs: Vec::new(),
            tier: None,
            model: None,
            exclude_makers: Vec::new(),
            seed: None,
            want: Vec::new(),
            count: None,
            aspect: None,
            min_width: None,
        }
    }

    #[test]
    fn flags_make_a_request_the_contract_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let brief = file("order.md", b"Say hello.\n");
        let faults = |request: &Value| caic::work_contract::faults("job-request", request).unwrap();

        let (request, files) = ask(brief.clone()).request("o-7-1").unwrap();
        assert_eq!(faults(&request), Vec::<String>::new());
        assert_eq!(request["request_id"], "r-7-1");
        assert_eq!(request["brief"]["sha256"], sha256_hex(b"Say hello.\n"));
        assert_eq!(files.brief, b"Say hello.\n");
        // What was not said is not in the request.
        for field in ["tier", "model", "seed", "want"] {
            assert_eq!(request.get(field), None, "{field}");
        }

        let logo = file("logo.svg", b"<svg/>");
        let odd = file("a=b.txt", b"text");
        let mut full = ask(brief.clone());
        full.inputs = vec![
            format!("{}=the logo, colour=blue", logo.display()),
            odd.display().to_string(),
        ];
        full.tier = Some("high".into());
        full.model = Some("m1".into());
        full.want = vec!["image/png".into(), "image/webp".into()];
        full.aspect = Some("16:9".into());
        full.min_width = Some(1280);
        let (request, _) = full.request("o-7-1").unwrap();
        assert_eq!(faults(&request), Vec::<String>::new());
        assert_eq!(request["inputs"][0]["path"], "logo.svg");
        assert_eq!(request["inputs"][0]["media_type"], "image/svg+xml");
        assert_eq!(request["inputs"][0]["role"], "the logo, colour=blue");
        assert_eq!(request["inputs"][1]["path"], "a=b.txt");
        assert_eq!(request["inputs"][1]["role"], "input");
        assert_eq!(request["want"]["count"], 1);

        // A slip is found by the same check a request file passes, and named.
        let mut slip = ask(brief);
        slip.want = vec!["png".into()];
        slip.aspect = Some("wide".into());
        let (request, _) = slip.request("o-7-1").unwrap();
        let named = faults(&request);
        assert!(
            named.iter().any(|f| f.starts_with("want.media_types.0: ")),
            "{named:?}"
        );
        assert!(
            named.iter().any(|f| f.starts_with("want.aspect: \"wide\"")),
            "{named:?}"
        );
    }

    #[test]
    fn what_cannot_be_an_order_is_said_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("order.md");
        std::fs::write(&brief, " \n").unwrap();
        let why = |ask: Ask| format!("{:#}", ask.request("o-1").err().unwrap());
        assert_eq!(why(ask(brief.clone())), "the brief is empty");
        std::fs::write(&brief, "Draw a hat.").unwrap();

        let mut shape = ask(brief.clone());
        shape.aspect = Some("1:1".into());
        assert!(why(shape).contains("say with --want of which type (image/png, "));

        let mut twice = ask(brief.clone());
        std::fs::create_dir(dir.path().join("more")).unwrap();
        for at in ["a.txt", "more/a.txt"] {
            std::fs::write(dir.path().join(at), "x").unwrap();
            twice.inputs.push(dir.path().join(at).display().to_string());
        }
        assert!(why(twice).starts_with("two inputs are called a.txt"));

        let mut folder = ask(brief);
        folder.inputs = vec![dir.path().join("more").display().to_string()];
        assert!(why(folder).ends_with("more is a folder: name the files in it"));
        let slip = why(ask("Write a line.".into()));
        assert!(slip.starts_with("cannot read Write a line.: "), "{slip}");
        assert!(slip.contains("--brief names a file"), "{slip}");
    }
}
